use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use mmdb::{NamespacedStateMutation, StateEntry, StateMutation, StateStore, StoreFormatDescriptor};
const RUNTIME_STORE_FORMAT_ID: &str = "miumiu-runtime-v2";

pub fn runtime_store_format() -> StoreFormatDescriptor {
    StoreFormatDescriptor::new(RUNTIME_STORE_FORMAT_ID)
        .expect("the MiuMiu runtime store format identifier is static and valid")
}

pub(crate) fn open_state_store(path: impl AsRef<Path>) -> anyhow::Result<StateStore> {
    Ok(StateStore::open_path(path, 0, &runtime_store_format())?)
}
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::llm::types::ChatMessage;
use crate::mcp::client::{McpConnectionStatus, McpToolInfo};
use crate::runtime::conversation::{
    ConversationDisposition, ConversationItemContent, ConversationStatus, ConversationTurnRecord,
};
use crate::runtime::run::{RunPhase, RunRecord, RunStatus};
use crate::skills::SkillPackage;
use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolOutcome};

const NS_CHAT_SESSIONS: &str = "runtime.chat_sessions";
const NS_CHAT_TURNS: &str = "runtime.chat_turns";
const NS_CHAT_MESSAGES: &str = "runtime.chat_messages";
const NS_TOOL_CALLS: &str = "runtime.tool_calls";
const NS_TOOL_CALLS_BY_TURN: &str = "runtime.tool_calls_by_turn";
const NS_CONVERSATION_TURNS: &str = "runtime.conversation_turns";
const NS_RUNS: &str = "runtime.runs";
const NS_MCP_SERVERS: &str = "runtime.mcp_servers";
const NS_MCP_TOOLS: &str = "runtime.mcp_tools";
const NS_SKILLS: &str = "runtime.skills";

pub use miumiu_contracts::log::ChatTurnEntry;

const NS_PROJECTS: &str = "runtime.projects";
pub use miumiu_contracts::session::ProjectRecord;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSessionSummary {
    pub session_id: String,
    pub title: String,
    pub preview: String,
    pub source: String,
    pub status: String,
    pub turn_count: usize,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

pub use crate::runtime::run::ToolCallEntry;

pub(crate) use crate::runtime::run::ToolReceiptFact;

/// Opaque authority to replace one durable running conversation with its
/// terminal projection. Runtime storage details never cross this interface.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TerminalConversationCommit {
    state_identity: usize,
    session_id: String,
    key: Vec<u8>,
    expected_revision: u64,
    value: Value,
}

impl std::fmt::Debug for TerminalConversationCommit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TerminalConversationCommit")
            .field("state", &"[sealed]")
            .field("key", &"[redacted]")
            .field("expected_revision", &self.expected_revision)
            .field("value", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveredTerminalStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// Runtime-neutral terminal facts needed by memory recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecoveredTerminalTurn {
    pub(crate) state_commit: TerminalConversationCommit,
    pub(crate) status: RecoveredTerminalStatus,
    pub(crate) committed_assistant_message_id: Option<String>,
    pub(crate) model_started: bool,
    pub(crate) tool_outcome_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuntimeSourceKind {
    ConversationItem { item_id: String, item_revision: u64 },
    ToolCall { tool_call_id: String },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RuntimeSourceSnapshot {
    pub(crate) session_id: String,
    pub(crate) run_id: String,
    pub(crate) observed_state_revision: u64,
    pub(crate) source: RuntimeSourceKind,
    pub(crate) bytes: Vec<u8>,
}

impl std::fmt::Debug for RuntimeSourceSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeSourceSnapshot")
            .field("session_id", &self.session_id)
            .field("run_id", &self.run_id)
            .field("observed_state_revision", &self.observed_state_revision)
            .field("source", &self.source)
            .field(
                "bytes",
                &format_args!("[redacted; {} bytes]", self.bytes.len()),
            )
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecoverBeginSource {
    NonTerminal,
    MissingCanonicalConversation,
    MissingCanonicalUserMessage,
    Ready {
        user_text: String,
        source: RuntimeSourceSnapshot,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatSessionRecord {
    session_id: String,
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    source: String,
    first_user: String,
    last_assistant: String,
    last_status: String,
    turn_count: usize,
    created_at_ts: u64,
    updated_at_ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMessage {
    turn_id: String,
    message: ChatMessage,
}

/// Durable operational state for the assistant runtime.
///
/// This store deliberately owns only mmdb's generic [`StateStore`]. Semantic
/// memory has a separate database and lifecycle, so resetting memory cannot
/// erase conversations, executions, workflows, or tool receipts.
#[derive(Clone)]
pub struct RuntimeStore {
    state: Arc<StateStore>,
    context: Arc<std::sync::RwLock<std::sync::Weak<crate::runtime::context::ContextCoordinator>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "purpose", rename_all = "snake_case")]
pub(crate) enum InternalSessionPurpose {
    HarnessChild {
        parent_run_id: String,
        run_id: String,
    },
    WorkContent {
        work_id: miumiu_core::WorkId,
    },
    WorkIntake,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SessionOwner {
    Work(miumiu_core::WorkId),
    Internal(InternalSessionPurpose),
}

impl RuntimeStore {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Ok(Self::new(Arc::new(open_state_store(path)?)))
    }

    pub fn new(state: Arc<StateStore>) -> Self {
        Self {
            state,
            context: Arc::new(std::sync::RwLock::new(std::sync::Weak::new())),
        }
    }

    pub(crate) fn attach_context(
        &self,
        context: &Arc<crate::runtime::context::ContextCoordinator>,
    ) {
        *self
            .context
            .write()
            .expect("context attachment lock poisoned") = Arc::downgrade(context);
    }

    fn context(&self) -> Option<Arc<crate::runtime::context::ContextCoordinator>> {
        self.context
            .read()
            .expect("context attachment lock poisoned")
            .upgrade()
    }

    pub(crate) fn state(&self) -> &StateStore {
        &self.state
    }

    pub(crate) fn shared_state(&self) -> Arc<StateStore> {
        Arc::clone(&self.state)
    }

    /// Content projections cannot survive a reset of their original authority.
    /// Run identities, effects and execution outcomes remain traceable.
    pub(crate) fn invalidate_context_projections(&self) -> anyhow::Result<()> {
        for namespace in [NS_CHAT_MESSAGES, NS_CONVERSATION_TURNS, NS_CHAT_SESSIONS] {
            self.state.replace_prefix(namespace, [], Vec::new())?;
        }
        for mut call in self.scan_state::<ToolCallEntry>(NS_TOOL_CALLS)? {
            call.arguments_json = None;
            call.result_json = None;
            call.error = Some("original context store was reset".into());
            self.put_state(NS_TOOL_CALLS, call.tool_call_id.as_bytes(), &call)?;
        }
        Ok(())
    }

    /// Seal the exact persisted running conversation revision for an atomic
    /// terminal memory commit. Callers must not persist `turn` separately.
    pub(crate) fn terminal_conversation_commit(
        &self,
        turn: &ConversationTurnRecord,
    ) -> anyhow::Result<TerminalConversationCommit> {
        let key = conversation_turn_key(turn);
        let running = self
            .state
            .get(NS_CONVERSATION_TURNS, &key)?
            .ok_or_else(|| anyhow::anyhow!("conversation run '{}' is not durable", turn.run_id))?;
        let running_turn: ConversationTurnRecord = serde_json::from_value(running.value)?;
        anyhow::ensure!(
            running_turn.run_id == turn.run_id
                && running_turn.session_id == turn.session_id
                && running_turn.status == ConversationStatus::Running,
            "terminal conversation must replace its durable running projection"
        );
        anyhow::ensure!(
            turn.status != ConversationStatus::Running,
            "terminal conversation projection must have a terminal status"
        );
        Ok(TerminalConversationCommit {
            state_identity: state_identity(&self.state),
            session_id: turn.session_id.clone(),
            key,
            expected_revision: running.revision,
            value: serde_json::to_value(turn)?,
        })
    }

    /// Atomically install the sealed terminal conversation and the caller's
    /// memory-owned ledger/outbox mutations in the shared runtime store.
    pub(crate) fn commit_terminal_memory(
        state: &StateStore,
        commit: TerminalConversationCommit,
        memory_mutations: Vec<NamespacedStateMutation>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            commit.state_identity == state_identity(state),
            "terminal conversation commit belongs to a different runtime store"
        );
        anyhow::ensure!(
            memory_mutations
                .iter()
                .all(|mutation| mutation.namespace() != NS_CONVERSATION_TURNS),
            "memory mutations cannot write the runtime conversation namespace"
        );
        let mut mutations = vec![turn_view_changed(&commit.session_id)];
        mutations.push(NamespacedStateMutation::new(
            NS_CONVERSATION_TURNS,
            StateMutation::Put {
                key: commit.key,
                value: commit.value,
                expected_revision: Some(commit.expected_revision),
            },
        ));
        mutations.extend(memory_mutations);
        state.apply_namespaced(mutations)?;
        Ok(())
    }

    /// Resolve and seal terminal runtime truth for restart reconciliation.
    /// Runtime persistence records remain private to this module; memory sees
    /// only the neutral terminal facts and an opaque commit capability.
    pub(crate) fn recover_terminal_turn(
        state: &StateStore,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<RecoveredTerminalTurn>> {
        let run = state
            .get(NS_RUNS, run_id.as_bytes())?
            .map(|entry| serde_json::from_value::<RunRecord>(entry.value))
            .transpose()?;
        let conversation_key = conversation_turn_key_from_ids(session_id, run_id);
        let Some(entry) = state.get(NS_CONVERSATION_TURNS, &conversation_key)? else {
            return Ok(None);
        };
        let mut conversation: ConversationTurnRecord = serde_json::from_value(entry.value.clone())?;
        anyhow::ensure!(
            conversation.session_id == session_id && conversation.run_id == run_id,
            "canonical conversation identity does not match its durable key"
        );
        let Some(status) = recovered_terminal_status(run.as_ref(), &conversation) else {
            return Ok(None);
        };
        finalize_recovered_conversation(
            &mut conversation,
            status,
            run.as_ref().and_then(|run| run.completed_at_ts),
            run.as_ref().and_then(|run| run.error.clone()),
        );
        let model_started =
            run.as_ref()
                .is_some_and(|run| run.phase != RunPhase::Prepare)
                || conversation.items.iter().any(|item| {
                    !matches!(&item.content, ConversationItemContent::UserMessage { .. })
                });
        let committed_assistant_message_id = (status == ConversationStatus::Completed)
            .then(|| {
                conversation.items.iter().rev().find_map(|item| {
                    matches!(
                        &item.content,
                        ConversationItemContent::AssistantMessage { .. }
                    )
                    .then(|| item.item_id.clone())
                })
            })
            .flatten();
        let tool_outcome_ids = terminal_tool_outcome_ids_from_state(state, run_id)?;
        Ok(Some(RecoveredTerminalTurn {
            state_commit: TerminalConversationCommit {
                state_identity: state_identity(state),
                session_id: session_id.into(),
                key: entry.key,
                expected_revision: entry.revision,
                value: serde_json::to_value(conversation)?,
            },
            status: match status {
                ConversationStatus::Completed => RecoveredTerminalStatus::Completed,
                ConversationStatus::Failed => RecoveredTerminalStatus::Failed,
                ConversationStatus::Cancelled => RecoveredTerminalStatus::Cancelled,
                ConversationStatus::Interrupted => RecoveredTerminalStatus::Interrupted,
                ConversationStatus::Running => unreachable!("terminal status was checked"),
            },
            committed_assistant_message_id,
            model_started,
            tool_outcome_ids,
        }))
    }

    pub(crate) fn recover_begin_source(
        state: &StateStore,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<RecoverBeginSource> {
        let run = runtime_run(state, run_id)?;
        let conversation = conversation_entry(state, session_id, run_id)?;
        let is_terminal = run
            .as_ref()
            .is_some_and(|run| run.status != RunStatus::Running)
            || conversation
                .as_ref()
                .is_some_and(|(_, turn)| turn.status != ConversationStatus::Running);
        if !is_terminal {
            return Ok(RecoverBeginSource::NonTerminal);
        }
        let Some((entry, turn)) = conversation else {
            return Ok(RecoverBeginSource::MissingCanonicalConversation);
        };
        let Some(item) = turn
            .items
            .iter()
            .find(|item| matches!(&item.content, ConversationItemContent::UserMessage { .. }))
        else {
            return Ok(RecoverBeginSource::MissingCanonicalUserMessage);
        };
        let ConversationItemContent::UserMessage { text, .. } = &item.content else {
            unreachable!("the canonical user item was matched above")
        };
        Ok(RecoverBeginSource::Ready {
            user_text: text.clone(),
            source: RuntimeSourceSnapshot {
                session_id: turn.session_id.clone(),
                run_id: turn.run_id.clone(),
                observed_state_revision: entry.revision,
                source: RuntimeSourceKind::ConversationItem {
                    item_id: item.item_id.clone(),
                    item_revision: item.revision,
                },
                bytes: text.as_bytes().to_vec(),
            },
        })
    }

    pub(crate) fn conversation_source(
        state: &StateStore,
        session_id: &str,
        run_id: &str,
        item_id: &str,
    ) -> anyhow::Result<Option<RuntimeSourceSnapshot>> {
        let Some((entry, turn)) = conversation_entry(state, session_id, run_id)? else {
            return Ok(None);
        };
        let Some(item) = turn.items.iter().find(|item| item.item_id == item_id) else {
            return Ok(None);
        };
        let bytes = conversation_text_bytes(&item.content)?;
        Ok(Some(RuntimeSourceSnapshot {
            session_id: turn.session_id.clone(),
            run_id: turn.run_id.clone(),
            observed_state_revision: entry.revision,
            source: RuntimeSourceKind::ConversationItem {
                item_id: item.item_id.clone(),
                item_revision: item.revision,
            },
            bytes,
        }))
    }

    pub(crate) fn matching_user_source(
        state: &StateStore,
        session_id: &str,
        run_id: &str,
        expected_text: &str,
    ) -> anyhow::Result<Option<RuntimeSourceSnapshot>> {
        let Some((entry, turn)) = conversation_entry(state, session_id, run_id)? else {
            return Ok(None);
        };
        let Some(item) = turn.items.iter().find(|item| {
            matches!(
                &item.content,
                ConversationItemContent::UserMessage { text, .. } if text == expected_text
            )
        }) else {
            return Ok(None);
        };
        Ok(Some(RuntimeSourceSnapshot {
            session_id: turn.session_id.clone(),
            run_id: turn.run_id.clone(),
            observed_state_revision: entry.revision,
            source: RuntimeSourceKind::ConversationItem {
                item_id: item.item_id.clone(),
                item_revision: item.revision,
            },
            bytes: expected_text.as_bytes().to_vec(),
        }))
    }

    pub(crate) fn tool_source(
        state: &StateStore,
        session_id: &str,
        run_id: &str,
        tool_call_id: &str,
    ) -> anyhow::Result<Option<RuntimeSourceSnapshot>> {
        let Some(entry) = state.get(NS_TOOL_CALLS, tool_call_id.as_bytes())? else {
            return Ok(None);
        };
        let call: ToolCallEntry = serde_json::from_value(entry.value)?;
        anyhow::ensure!(
            call.session_id == session_id
                && call.turn_id == run_id
                && call.tool_call_id == tool_call_id,
            "canonical tool-call identity does not match the requested source"
        );
        anyhow::ensure!(
            call.outcome.is_some(),
            "running tool calls cannot back terminal memory evidence"
        );
        let bytes = serde_json::to_vec(&call)?;
        Ok(Some(RuntimeSourceSnapshot {
            session_id: call.session_id,
            run_id: call.turn_id,
            observed_state_revision: entry.revision,
            source: RuntimeSourceKind::ToolCall {
                tool_call_id: call.tool_call_id,
            },
            bytes,
        }))
    }

    pub(crate) fn resolve_source(
        state: &StateStore,
        session_id: &str,
        run_id: &str,
        observed_state_revision: u64,
        source: &RuntimeSourceKind,
    ) -> anyhow::Result<Vec<u8>> {
        match source {
            RuntimeSourceKind::ConversationItem {
                item_id,
                item_revision,
            } => {
                let Some((entry, turn)) = conversation_entry(state, session_id, run_id)? else {
                    anyhow::bail!("canonical conversation source is unavailable")
                };
                anyhow::ensure!(
                    entry.revision >= observed_state_revision,
                    "canonical conversation revision moved backwards"
                );
                let item = turn
                    .items
                    .iter()
                    .find(|item| item.item_id == *item_id)
                    .ok_or_else(|| anyhow::anyhow!("canonical conversation item is unavailable"))?;
                anyhow::ensure!(
                    item.revision == *item_revision,
                    "canonical conversation item revision no longer matches its evidence pin"
                );
                conversation_text_bytes(&item.content)
            }
            RuntimeSourceKind::ToolCall { tool_call_id } => {
                let Some(entry) = state.get(NS_TOOL_CALLS, tool_call_id.as_bytes())? else {
                    anyhow::bail!("canonical tool-call source is unavailable")
                };
                anyhow::ensure!(
                    entry.revision == observed_state_revision,
                    "canonical tool-call revision no longer matches its evidence pin"
                );
                let call: ToolCallEntry = serde_json::from_value(entry.value)?;
                anyhow::ensure!(
                    call.session_id == session_id
                        && call.turn_id == run_id
                        && call.tool_call_id == *tool_call_id,
                    "canonical tool-call identity no longer matches its evidence pin"
                );
                anyhow::ensure!(
                    call.outcome.is_some(),
                    "running tool calls cannot back terminal memory evidence"
                );
                Ok(serde_json::to_vec(&call)?)
            }
        }
    }

    pub(crate) fn run_is_terminal(state: &StateStore, run_id: &str) -> anyhow::Result<bool> {
        Ok(runtime_run(state, run_id)?.is_some_and(|run| run.status != RunStatus::Running))
    }

    /// Missing legacy ownership is unclaimed. A durable JSON null is an
    /// ordinary chat claim; a WorkId is an immutable work claim.
    pub(crate) fn work_session_owner(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<miumiu_core::WorkId>> {
        Ok(self
            .state
            .get("runtime.work_sessions", session_id)?
            .map(|entry| serde_json::from_value::<Option<SessionOwner>>(entry.value))
            .transpose()?
            .flatten()
            .and_then(|owner| match owner {
                SessionOwner::Work(id) => Some(id),
                SessionOwner::Internal(_) => None,
            }))
    }

    /// Unclaimed legacy history and durable ordinary claims may be recovered
    /// as chat. Execution and internal-content ownership both exclude it.
    pub(crate) fn is_chat_session(&self, session_id: &str) -> anyhow::Result<bool> {
        Ok(self
            .state
            .get("runtime.work_sessions", session_id)?
            .is_none_or(|e| e.value.is_null()))
    }

    pub(crate) fn assert_chat_session(&self, session_id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.is_chat_session(session_id)?,
            "session is owned by persistent work"
        );
        Ok(())
    }

    /// Claims the session before any ordinary history mutation, so a racing
    /// work reservation cannot take it over between checking and writing.
    pub(crate) fn claim_chat_session(&self, session_id: &str) -> anyhow::Result<()> {
        match self.state.get("runtime.work_sessions", session_id)? {
            Some(entry) => {
                let owner: Option<SessionOwner> = serde_json::from_value(entry.value)?;
                anyhow::ensure!(owner.is_none(), "session is owned by persistent work");
            }
            None => match self
                .state
                .apply_namespaced(vec![NamespacedStateMutation::new(
                    "runtime.work_sessions",
                    StateMutation::Put {
                        key: session_id.as_bytes().to_vec(),
                        value: serde_json::Value::Null,
                        expected_revision: Some(0),
                    },
                )]) {
                Ok(()) => {}
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => {
                    self.assert_chat_session(session_id)?
                }
                Err(error) => return Err(error.into()),
            },
        }
        self.state.confirm_durable()?;
        Ok(())
    }

    /// The same immutable claim row excludes both ordinary chat and worker
    /// reservations. Register before writing an internal history original.
    pub(crate) fn claim_internal_session(
        &self,
        session_id: &str,
        purpose: InternalSessionPurpose,
    ) -> anyhow::Result<()> {
        let value = serde_json::to_value(&purpose)?;
        if let Some(entry) = self.state.get("runtime.work_sessions", session_id)? {
            anyhow::ensure!(entry.value == value, "session already has another owner");
        } else {
            anyhow::ensure!(
                self.state.get(NS_CHAT_SESSIONS, session_id)?.is_none(),
                "session already belongs to chat"
            );
            match self.state.apply(
                "runtime.work_sessions",
                vec![StateMutation::Put {
                    key: session_id.as_bytes().to_vec(),
                    value: value.clone(),
                    expected_revision: Some(0),
                }],
            ) {
                Ok(()) => {}
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => {
                    anyhow::ensure!(
                        self.state
                            .get("runtime.work_sessions", session_id)?
                            .is_some_and(|e| e.value == value),
                        "session ownership changed"
                    );
                }
                Err(e) => return Err(e.into()),
            }
        }
        self.state.confirm_durable()?;
        Ok(())
    }

    /// Allocate an opaque session for this internal purpose. A human session
    /// whose name happens to resemble an old work prefix remains untouched.
    pub(crate) fn internal_session(
        &self,
        purpose: InternalSessionPurpose,
    ) -> anyhow::Result<String> {
        const NS: &str = "runtime.internal_sessions_v1";
        let key = serde_json::to_string(&purpose)?;
        for _ in 0..8 {
            if let Some(entry) = self.state.get(NS, &key)? {
                let session: String = serde_json::from_value(entry.value)?;
                self.claim_internal_session(&session, purpose.clone())?;
                return Ok(session);
            }
            let session = format!("internal-{}", uuid::Uuid::new_v4());
            let writes = vec![
                NamespacedStateMutation::new(
                    "runtime.work_sessions",
                    StateMutation::Put {
                        key: session.as_bytes().to_vec(),
                        value: serde_json::to_value(&purpose)?,
                        expected_revision: Some(0),
                    },
                ),
                NamespacedStateMutation::new(
                    NS,
                    StateMutation::Put {
                        key: key.as_bytes().to_vec(),
                        value: serde_json::to_value(&session)?,
                        expected_revision: Some(0),
                    },
                ),
            ];
            match self.state.apply_namespaced(writes) {
                Ok(()) => {
                    self.state.confirm_durable()?;
                    return Ok(session);
                }
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("internal session allocation is busy")
    }

    pub(crate) fn backfill_internal_session(
        &self,
        session_id: &str,
        purpose: InternalSessionPurpose,
    ) -> anyhow::Result<()> {
        if self
            .state
            .get("runtime.work_sessions", session_id)?
            .is_some()
            || self.state.get(NS_CHAT_SESSIONS, session_id)?.is_some()
        {
            return Ok(());
        }
        self.claim_internal_session(session_id, purpose)
    }

    pub async fn ensure_chat_session(&self, session_id: &str, source: &str) -> anyhow::Result<()> {
        self.claim_chat_session(session_id)?;
        let now = now_u64();
        let mut session = self
            .get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
            .unwrap_or(ChatSessionRecord {
                session_id: session_id.to_string(),
                title: None,
                project_id: None,
                source: source.to_string(),
                first_user: String::new(),
                last_assistant: String::new(),
                last_status: "idle".to_string(),
                turn_count: 0,
                created_at_ts: now,
                updated_at_ts: now,
            });
        session.updated_at_ts = now;
        self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)
    }

    pub async fn set_chat_session_title_if_empty(
        &self,
        session_id: &str,
        title: &str,
    ) -> anyhow::Result<()> {
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() {
            return Ok(());
        }
        self.ensure_chat_session(session_id, "chat").await?;
        let Some(mut session): Option<ChatSessionRecord> =
            self.get_state(NS_CHAT_SESSIONS, session_id.as_bytes())?
        else {
            return Ok(());
        };
        if session.title.as_deref().is_none_or(str::is_empty) {
            session.title = Some(title);
            self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn start_chat_turn(&self, session_id: &str, turn_id: &str) -> anyhow::Result<()> {
        self.ensure_chat_session(session_id, "chat").await?;
        let existing: Option<ChatTurnEntry> = self.get_state(NS_CHAT_TURNS, turn_id.as_bytes())?;
        let now = now_u64();
        let turn = ChatTurnEntry {
            turn_id: turn_id.to_string(),
            session_id: session_id.to_string(),
            status: "running".to_string(),
            error: None,
            started_at_ts: existing.as_ref().map_or(now, |turn| turn.started_at_ts),
            completed_at_ts: None,
        };
        self.put_state(NS_CHAT_TURNS, turn_id.as_bytes(), &turn)?;

        if let Some(mut session) =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
        {
            if existing.is_none() {
                session.turn_count = session.turn_count.saturating_add(1);
            }
            session.last_status = "running".to_string();
            session.updated_at_ts = now;
            self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn finish_chat_turn(
        &self,
        turn_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(mut turn): Option<ChatTurnEntry> =
            self.get_state(NS_CHAT_TURNS, turn_id.as_bytes())?
        else {
            return Ok(());
        };
        let now = now_u64();
        turn.status = status.to_string();
        turn.error = error.map(str::to_string);
        turn.completed_at_ts = Some(now);
        self.put_state(NS_CHAT_TURNS, turn_id.as_bytes(), &turn)?;

        if let Some(mut session) =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, turn.session_id.as_bytes())?
        {
            session.last_status = status.to_string();
            session.updated_at_ts = now;
            self.put_state(NS_CHAT_SESSIONS, turn.session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn persist_session_messages(
        &self,
        session_id: &str,
        turn_id: &str,
        messages: &[ChatMessage],
    ) -> anyhow::Result<()> {
        let work_owner = self.work_session_owner(session_id)?;
        if let Some(owner) = work_owner {
            let run = runtime_run(&self.state, turn_id)?
                .ok_or_else(|| anyhow::anyhow!("work run missing"))?;
            anyhow::ensure!(
                run.thread_id == session_id
                    && run.kind == crate::runtime::run::RunKind::Work
                    && run.work.is_some_and(|binding| binding.work_id == owner),
                "message write is not owned by this work"
            );
        }
        if work_owner.is_none() {
            self.claim_chat_session(session_id)?;
        }
        let prefix = scoped_prefix(session_id);
        let entries = messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let mut key = prefix.clone();
                key.extend_from_slice(&(index as u64).to_be_bytes());
                Ok((
                    key,
                    serde_json::to_value(StoredMessage {
                        turn_id: turn_id.to_string(),
                        message: message.clone(),
                    })?,
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        self.state
            .replace_prefix(NS_CHAT_MESSAGES, &prefix, entries)?;

        if work_owner.is_some() {
            return Ok(());
        }
        self.ensure_chat_session(session_id, "chat").await?;
        if let Some(mut session) =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
        {
            if let Some(first_user) = messages
                .iter()
                .find(|message| message.role() == "user")
                .map(ChatMessage::text_for_storage)
            {
                session.first_user = strip_dynamic_context(&first_user).to_string();
            }
            if let Some(last_assistant) = messages
                .iter()
                .rev()
                .filter(|message| message.role() == "assistant")
                .map(ChatMessage::text_for_storage)
                .find(|text| !text.starts_with("[tool call:"))
            {
                session.last_assistant = last_assistant;
            }
            session.updated_at_ts = now_u64();
            self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn persisted_chat_history_turn_id(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<String>> {
        let entry = self
            .state
            .scan_prefix(NS_CHAT_MESSAGES, scoped_prefix(session_id), 1)?
            .into_iter()
            .next();
        entry
            .map(|entry| {
                serde_json::from_value::<StoredMessage>(entry.value)
                    .map(|stored| stored.turn_id)
                    .map_err(Into::into)
            })
            .transpose()
    }

    pub async fn commit_session_undo(
        &self,
        session_id: &str,
        run_id: &str,
        messages: Option<(&str, &[ChatMessage])>,
    ) -> anyhow::Result<bool> {
        self.claim_chat_session(session_id)?;
        let turn_key = conversation_turn_key_from_ids(session_id, run_id);
        let Some(turn_entry) = self.state.get(NS_CONVERSATION_TURNS, &turn_key)? else {
            return Ok(false);
        };
        let mut turn: ConversationTurnRecord = serde_json::from_value(turn_entry.value.clone())?;
        anyhow::ensure!(
            turn.session_id == session_id && turn.run_id == run_id,
            "conversation turn identity mismatch"
        );
        if turn.disposition != ConversationDisposition::Visible {
            return Ok(false);
        }
        turn.disposition = ConversationDisposition::Undone;
        let mut mutations = vec![NamespacedStateMutation::new(
            NS_CONVERSATION_TURNS,
            StateMutation::Put {
                key: turn_key,
                value: serde_json::to_value(turn)?,
                expected_revision: Some(turn_entry.revision),
            },
        )];

        mutations.push(turn_view_changed(session_id));
        if let Some((history_turn_id, messages)) = messages {
            let prefix = scoped_prefix(session_id);
            let mut existing = self
                .state
                .scan_prefix(NS_CHAT_MESSAGES, &prefix, usize::MAX)?
                .into_iter()
                .map(|entry| (entry.key, entry.revision))
                .collect::<BTreeMap<_, _>>();
            for (index, message) in messages.iter().enumerate() {
                let mut key = prefix.clone();
                key.extend_from_slice(&(index as u64).to_be_bytes());
                let expected_revision = existing.remove(&key).unwrap_or(0);
                mutations.push(NamespacedStateMutation::new(
                    NS_CHAT_MESSAGES,
                    StateMutation::Put {
                        key,
                        value: serde_json::to_value(StoredMessage {
                            turn_id: history_turn_id.to_string(),
                            message: message.clone(),
                        })?,
                        expected_revision: Some(expected_revision),
                    },
                ));
            }
            mutations.extend(existing.into_iter().map(|(key, revision)| {
                NamespacedStateMutation::new(
                    NS_CHAT_MESSAGES,
                    StateMutation::Delete {
                        key,
                        expected_revision: Some(revision),
                    },
                )
            }));
        }

        // Native history owns the model view. Persist its disposition before
        // publishing the cache change, so restart cannot restore an undone turn.
        // If the cache write fails, the native notice still governs recovery.
        if let Some(context) = self.context() {
            context
                .set_disposition(session_id, run_id, ConversationDisposition::Undone)
                .await?;
        }
        self.state.apply_namespaced(mutations)?;
        Ok(true)
    }

    pub async fn record_tool_call_start(
        &self,
        session_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &Value,
        effect_contract: ToolEffectContract,
    ) -> anyhow::Result<()> {
        self.record_tool_call_start_with_memory_exposure(
            session_id,
            turn_id,
            tool_call_id,
            tool_name,
            arguments,
            effect_contract,
            MemoryExposureContract::none(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_tool_call_start_with_memory_exposure(
        &self,
        session_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &Value,
        effect_contract: ToolEffectContract,
        memory_exposure: MemoryExposureContract,
    ) -> anyhow::Result<()> {
        self.write_tool_call_start(
            session_id,
            turn_id,
            tool_call_id,
            tool_name,
            arguments,
            effect_contract,
            memory_exposure,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_tool_call_start_with_memory_exposure(
        &self,
        session_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &Value,
        effect_contract: ToolEffectContract,
        memory_exposure: MemoryExposureContract,
    ) -> anyhow::Result<()> {
        self.write_tool_call_start(
            session_id,
            turn_id,
            tool_call_id,
            tool_name,
            arguments,
            effect_contract,
            memory_exposure,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_tool_call_start(
        &self,
        session_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &Value,
        effect_contract: ToolEffectContract,
        memory_exposure: MemoryExposureContract,
        allow_replace: bool,
    ) -> anyhow::Result<()> {
        let existing_entry = self.state.get(NS_TOOL_CALLS, tool_call_id.as_bytes())?;
        anyhow::ensure!(
            allow_replace || existing_entry.is_none(),
            "tool call `{tool_call_id}` already exists"
        );
        let existing = existing_entry
            .as_ref()
            .map(|entry| serde_json::from_value::<ToolCallEntry>(entry.value.clone()))
            .transpose()?;
        let call = ToolCallEntry {
            tool_call_id: tool_call_id.to_string(),
            session_id: session_id.to_string(),
            turn_id: turn_id.to_string(),
            tool_name: tool_name.to_string(),
            effect_contract,
            memory_exposure,
            arguments_json: Some(serde_json::to_string(arguments)?),
            result_json: None,
            status: "running".to_string(),
            outcome: None,
            error: None,
            started_at_ts: existing
                .as_ref()
                .map_or_else(now_u64, |call| call.started_at_ts),
            completed_at_ts: None,
        };
        let index_key = turn_tool_call_index_key(turn_id, tool_call_id);
        let index_entry = self.state.get(NS_TOOL_CALLS_BY_TURN, &index_key)?;
        let mut mutations = Vec::with_capacity(3);
        if let Some(existing) = existing.as_ref().filter(|call| call.turn_id != turn_id) {
            let stale_key = turn_tool_call_index_key(&existing.turn_id, tool_call_id);
            if let Some(stale_entry) = self.state.get(NS_TOOL_CALLS_BY_TURN, &stale_key)? {
                mutations.push(NamespacedStateMutation::new(
                    NS_TOOL_CALLS_BY_TURN,
                    StateMutation::Delete {
                        key: stale_key,
                        expected_revision: Some(stale_entry.revision),
                    },
                ));
            }
        }
        mutations.extend([
            NamespacedStateMutation::new(
                NS_TOOL_CALLS,
                StateMutation::Put {
                    key: tool_call_id.as_bytes().to_vec(),
                    value: serde_json::to_value(call)?,
                    expected_revision: Some(if allow_replace {
                        existing_entry.as_ref().map_or(0, |entry| entry.revision)
                    } else {
                        0
                    }),
                },
            ),
            NamespacedStateMutation::new(
                NS_TOOL_CALLS_BY_TURN,
                StateMutation::Put {
                    key: index_key,
                    value: serde_json::to_value(tool_call_id)?,
                    expected_revision: Some(index_entry.as_ref().map_or(0, |entry| entry.revision)),
                },
            ),
        ]);
        self.state.apply_namespaced(mutations)?;
        Ok(())
    }

    pub async fn record_tool_call_end(
        &self,
        tool_call_id: &str,
        result: &str,
        outcome: ToolOutcome,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(entry) = self.state.get(NS_TOOL_CALLS, tool_call_id.as_bytes())? else {
            return Ok(());
        };
        let mut call: ToolCallEntry = serde_json::from_value(entry.value)?;
        call.result_json = Some(result.to_string());
        call.status = if outcome.is_success() {
            "completed"
        } else {
            "failed"
        }
        .to_string();
        call.outcome = Some(outcome);
        call.error = error.map(str::to_string);
        call.completed_at_ts = Some(now_u64());
        let index_key = turn_tool_call_index_key(&call.turn_id, tool_call_id);
        let index_entry = self.state.get(NS_TOOL_CALLS_BY_TURN, &index_key)?;
        self.state.apply_namespaced(vec![
            NamespacedStateMutation::new(
                NS_TOOL_CALLS,
                StateMutation::Put {
                    key: tool_call_id.as_bytes().to_vec(),
                    value: serde_json::to_value(call)?,
                    expected_revision: Some(entry.revision),
                },
            ),
            NamespacedStateMutation::new(
                NS_TOOL_CALLS_BY_TURN,
                StateMutation::Put {
                    key: index_key,
                    value: serde_json::to_value(tool_call_id)?,
                    expected_revision: Some(index_entry.as_ref().map_or(0, |entry| entry.revision)),
                },
            ),
        ])?;
        Ok(())
    }

    pub async fn list_recent_turns(&self, limit: usize) -> anyhow::Result<Vec<ChatTurnEntry>> {
        let mut turns = self.scan_state(NS_CHAT_TURNS)?;
        turns.sort_by_key(|turn: &ChatTurnEntry| std::cmp::Reverse(turn.started_at_ts));
        turns.truncate(limit);
        Ok(turns)
    }

    pub(crate) async fn interrupt_running_chat_turns(&self, error: &str) -> anyhow::Result<usize> {
        let running = self
            .scan_state::<ChatTurnEntry>(NS_CHAT_TURNS)?
            .into_iter()
            .filter(|turn| turn.status == "running")
            .map(|turn| turn.turn_id)
            .collect::<Vec<_>>();
        let mut interrupted = 0;
        for turn_id in &running {
            if crate::harness::ledger::AttemptLedger::preserve_run(&self.state, turn_id)? {
                continue;
            }
            interrupted += 1;
            self.finish_chat_turn(turn_id, "interrupted", Some(error))
                .await?;
        }
        Ok(interrupted)
    }

    pub async fn list_chat_sessions(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<ChatSessionSummary>> {
        let mut explicit_titles = std::collections::HashSet::new();
        let mut sessions = self
            .scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)?
            .into_iter()
            .map(|session| {
                let session_id = session.session_id.clone();
                if session
                    .title
                    .as_deref()
                    .is_some_and(|title| !title.trim().is_empty())
                {
                    explicit_titles.insert(session_id.clone());
                }
                (
                    session_id,
                    ChatSessionSummary {
                        title: session
                            .title
                            .filter(|title| !title.trim().is_empty())
                            .unwrap_or_else(|| {
                                if session.first_user.is_empty() {
                                    session.session_id.clone()
                                } else {
                                    session.first_user.clone()
                                }
                            }),
                        preview: if session.last_assistant.trim().is_empty() {
                            session.first_user.clone()
                        } else {
                            session.last_assistant.clone()
                        },
                        session_id: session.session_id,
                        source: session.source,
                        status: session.last_status,
                        turn_count: session.turn_count,
                        created_at_ts: session.created_at_ts,
                        updated_at_ts: session.updated_at_ts,
                        project_id: session.project_id,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        let mut typed_counts = BTreeMap::<String, usize>::new();
        let mut turns = self.scan_state::<ConversationTurnRecord>(NS_CONVERSATION_TURNS)?;
        turns.sort_by_key(|turn| turn.started_at_ts);
        for turn in turns {
            let session_id = turn.session_id.clone();
            let summary =
                sessions
                    .entry(session_id.clone())
                    .or_insert_with(|| ChatSessionSummary {
                        session_id: session_id.clone(),
                        title: session_id.clone(),
                        preview: String::new(),
                        source: "chat".to_string(),
                        status: "idle".to_string(),
                        turn_count: 0,
                        created_at_ts: turn.started_at_ts,
                        updated_at_ts: turn.started_at_ts,
                        project_id: None,
                    });
            summary.created_at_ts = summary.created_at_ts.min(turn.started_at_ts);
            summary.updated_at_ts = summary
                .updated_at_ts
                .max(turn.completed_at_ts.unwrap_or(turn.started_at_ts));
            summary.status = conversation_status_label(turn.status).to_string();
            let typed_count = typed_counts.entry(session_id).or_insert_with(|| {
                summary.turn_count = 0;
                summary.preview.clear();
                0
            });

            if turn.disposition != ConversationDisposition::Visible {
                continue;
            }
            if let Some(user) = conversation_user_text(&turn) {
                *typed_count += 1;
                summary.turn_count = *typed_count;
                if summary.title == summary.session_id || summary.title.trim().is_empty() {
                    summary.title = strip_dynamic_context(user).to_string();
                }
            }
            if let Some(preview) = conversation_preview(&turn) {
                summary.preview = preview.to_string();
            }
        }

        let mut visible = Vec::new();
        for session in sessions.into_values() {
            if self.is_chat_session(&session.session_id)? {
                visible.push(session);
            }
        }
        let mut sessions = visible;
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ts));
        sessions.truncate(limit);
        if let Some(context) = self.context() {
            for session in &mut sessions {
                let turns = context.conversation(&session.session_id).await?;
                let visible = turns
                    .iter()
                    .filter(|turn| turn.disposition == ConversationDisposition::Visible)
                    .collect::<Vec<_>>();
                if !explicit_titles.contains(&session.session_id)
                    || session.title.trim().is_empty()
                {
                    session.title = visible
                        .iter()
                        .find_map(|turn| conversation_user_text(turn))
                        .map_or_else(|| session.session_id.clone(), str::to_owned);
                }
                session.preview = visible
                    .iter()
                    .rev()
                    .find_map(|turn| conversation_preview(turn))
                    .unwrap_or_default()
                    .to_owned();
                session.turn_count = visible.len();
            }
        }
        Ok(sessions)
    }

    pub async fn load_chat_messages(&self, session_id: &str) -> anyhow::Result<Vec<ChatMessage>> {
        if let Some(context) = self.context() {
            return Ok(crate::llm::providers::convert::rig_messages_to_chat(
                &context.restore_window(session_id).await?,
            ));
        }
        Ok(self
            .state
            .scan_prefix(NS_CHAT_MESSAGES, scoped_prefix(session_id), usize::MAX)?
            .into_iter()
            .map(|entry| serde_json::from_value::<StoredMessage>(entry.value))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|stored| stored.message)
            .collect())
    }

    pub async fn list_recent_tool_calls(&self, limit: usize) -> anyhow::Result<Vec<ToolCallEntry>> {
        let mut calls = self.scan_state(NS_TOOL_CALLS)?;
        calls.sort_by_key(|call: &ToolCallEntry| std::cmp::Reverse(call.started_at_ts));
        calls.truncate(limit);
        if let Some(context) = self.context() {
            let mut originals = Vec::with_capacity(calls.len());
            for call in calls {
                originals.push(context.tool_view(call).await?);
            }
            return Ok(originals);
        }
        Ok(calls)
    }

    pub async fn get_tool_call(&self, tool_call_id: &str) -> anyhow::Result<Option<ToolCallEntry>> {
        let call: Option<ToolCallEntry> = self.get_state(NS_TOOL_CALLS, tool_call_id.as_bytes())?;
        if let (Some(context), Some(call)) = (self.context(), call.as_ref()) {
            return Ok(Some(context.tool_view(call.clone()).await?));
        }
        Ok(call)
    }

    /// Bounded receipt facts, without loading model-visible arguments or results.
    pub(crate) fn tool_receipts(
        &self,
        turn_id: &str,
        after: Option<&[u8]>,
    ) -> anyhow::Result<(Vec<ToolReceiptFact>, Option<Vec<u8>>)> {
        let prefix = scoped_prefix(turn_id);
        anyhow::ensure!(
            after.is_none_or(|a| a.starts_with(&prefix)),
            "invalid tool receipt cursor"
        );
        let page = self
            .state
            .scan_page_after(NS_TOOL_CALLS_BY_TURN, &prefix, after, 50, 200)?;
        let mut facts = Vec::new();
        for index in page.entries {
            let id: String = serde_json::from_value(index.value)?;
            let call: ToolCallEntry = self
                .get_state(NS_TOOL_CALLS, id.as_bytes())?
                .ok_or_else(|| anyhow::anyhow!("tool receipt index has no call"))?;
            anyhow::ensure!(
                call.turn_id == turn_id,
                "tool receipt belongs to another turn"
            );
            facts.push(ToolReceiptFact {
                role: call
                    .effect_contract
                    .work_role
                    .unwrap_or_else(|| crate::tools::types::WorkToolRole::legacy(&call.tool_name)),
                id,
                name: call.tool_name,
                outcome: call.outcome,
                terminal: call.completed_at_ts.is_some(),
            });
        }
        Ok((facts, page.next_after))
    }

    /// Stable identifiers for terminal tool receipts belonging to one turn.
    /// Running calls are deliberately excluded because they have no truthful
    /// outcome yet and therefore cannot be captured as memory evidence.
    pub async fn terminal_tool_outcome_ids(&self, turn_id: &str) -> anyhow::Result<Vec<String>> {
        terminal_tool_outcome_ids_from_state(&self.state, turn_id)
    }

    pub async fn upsert_conversation_turn(
        &self,
        turn: &ConversationTurnRecord,
    ) -> anyhow::Result<()> {
        if turn.run_kind != crate::runtime::run::RunKind::Chat {
            if let Some(context) = self.context() {
                context.record_presentation(turn).await?;
            }
        }
        self.cache_conversation_turn(turn)
    }

    pub(crate) fn cache_conversation_turn(
        &self,
        turn: &ConversationTurnRecord,
    ) -> anyhow::Result<()> {
        self.state.apply_namespaced(vec![
            turn_view_changed(&turn.session_id),
            NamespacedStateMutation::new(
                NS_CONVERSATION_TURNS,
                StateMutation::Put {
                    key: conversation_turn_key(turn),
                    value: serde_json::to_value(turn)?,
                    expected_revision: None,
                },
            ),
        ])?;
        Ok(())
    }

    pub async fn load_conversation_turns(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<ConversationTurnRecord>> {
        if let Some(context) = self.context() {
            return context.conversation(session_id).await;
        }
        self.cached_conversation_turns(session_id).await
    }

    pub(crate) async fn cached_conversation_turns(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<ConversationTurnRecord>> {
        let mut turns = self.scan_state_prefix(NS_CONVERSATION_TURNS, scoped_prefix(session_id))?;
        turns.sort_by_key(|turn: &ConversationTurnRecord| turn.started_at_ts);
        Ok(turns)
    }

    pub async fn get_conversation_turn(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<ConversationTurnRecord>> {
        if let Some(context) = self.context() {
            for _ in 0..3 {
                let reader = context.session_reader(session_id).await?;
                let turn = reader.find(run_id).await;
                if reader.current().await? {
                    return turn;
                }
            }
            anyhow::bail!("conversation changed repeatedly while locating turn");
        }
        self.cached_conversation_turn(session_id, run_id).await
    }

    pub(crate) async fn cached_conversation_turn(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<ConversationTurnRecord>> {
        self.get_state(
            NS_CONVERSATION_TURNS,
            &conversation_turn_key_from_ids(session_id, run_id),
        )
    }

    pub async fn set_conversation_disposition(
        &self,
        session_id: &str,
        run_id: &str,
        disposition: ConversationDisposition,
    ) -> anyhow::Result<bool> {
        self.claim_chat_session(session_id)?;
        let Some(mut turn) = self.get_conversation_turn(session_id, run_id).await? else {
            return Ok(false);
        };
        if let Some(context) = self.context() {
            context
                .set_disposition(session_id, run_id, disposition)
                .await?;
        }
        turn.disposition = disposition;
        self.upsert_conversation_turn(&turn).await?;
        Ok(true)
    }

    pub async fn clear_conversation_turns(&self, session_id: &str) -> anyhow::Result<()> {
        self.claim_chat_session(session_id)?;
        if let Some(context) = self.context() {
            context.clear_session_view(session_id).await?;
        }
        self.state
            .replace_prefix(NS_CONVERSATION_TURNS, scoped_prefix(session_id), Vec::new())?;
        Ok(())
    }

    /// Delete chat sources after the runtime-memory capability has proved that
    /// no nonterminal outbox job still references this session.
    pub async fn list_projects(&self) -> anyhow::Result<Vec<ProjectRecord>> {
        let mut projects = self.scan_state::<ProjectRecord>(NS_PROJECTS)?;
        projects.sort_by(|a, b| {
            b.updated_at_ts
                .cmp(&a.updated_at_ts)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(projects)
    }

    pub async fn get_project(&self, project_id: &str) -> anyhow::Result<Option<ProjectRecord>> {
        self.get_state(NS_PROJECTS, project_id.as_bytes())
    }

    pub async fn create_project(
        &self,
        name: &str,
        workspace_root: Option<String>,
        instructions: Option<String>,
    ) -> anyhow::Result<ProjectRecord> {
        let trimmed_name = normalize_single_line_text(name);
        anyhow::ensure!(!trimmed_name.is_empty(), "project name must not be empty");
        let workspace_root = normalize_project_workspace_root(workspace_root)?;
        let instructions = normalize_optional_block_text(instructions);
        let now = now_u64();
        let project = ProjectRecord {
            id: format!("proj-{}", ulid::Ulid::new()),
            name: trimmed_name,
            workspace_root,
            instructions,
            created_at_ts: now,
            updated_at_ts: now,
        };
        self.put_state(NS_PROJECTS, project.id.as_bytes(), &project)?;
        Ok(project)
    }

    pub async fn update_project(
        &self,
        project_id: &str,
        name: Option<String>,
        workspace_root: Option<Option<String>>,
        instructions: Option<Option<String>>,
    ) -> anyhow::Result<Option<ProjectRecord>> {
        let Some(mut project) = self.get_project(project_id).await? else {
            return Ok(None);
        };
        if let Some(name) = name {
            let trimmed = normalize_single_line_text(&name);
            anyhow::ensure!(!trimmed.is_empty(), "project name must not be empty");
            project.name = trimmed;
        }
        if let Some(root) = workspace_root {
            project.workspace_root = normalize_project_workspace_root(root)?;
        }
        if let Some(instr) = instructions {
            project.instructions = normalize_optional_block_text(instr);
        }
        project.updated_at_ts = now_u64();
        self.put_state(NS_PROJECTS, project.id.as_bytes(), &project)?;
        Ok(Some(project))
    }

    pub async fn delete_project(&self, project_id: &str) -> anyhow::Result<bool> {
        if self.get_project(project_id).await?.is_none() {
            return Ok(false);
        }
        self.state.apply(
            NS_PROJECTS,
            vec![StateMutation::Delete {
                key: project_id.as_bytes().to_vec(),
                expected_revision: None,
            }],
        )?;
        let now = now_u64();
        let sessions = self.scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)?;
        for mut session in sessions {
            if session.project_id.as_deref() == Some(project_id) {
                session.project_id = None;
                session.updated_at_ts = now;
                self.put_state(NS_CHAT_SESSIONS, session.session_id.as_bytes(), &session)?;
            }
        }
        Ok(true)
    }

    pub fn session_project_sync(&self, session_id: &str) -> anyhow::Result<Option<ProjectRecord>> {
        let Some(session) =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
        else {
            return Ok(None);
        };
        match session.project_id {
            Some(project_id) => self.get_state(NS_PROJECTS, project_id.as_bytes()),
            None => Ok(None),
        }
    }

    pub async fn session_project(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<ProjectRecord>> {
        self.session_project_sync(session_id)
    }

    pub async fn get_chat_session_summary(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<ChatSessionSummary>> {
        let sessions = self.list_chat_sessions(usize::MAX).await?;
        Ok(sessions
            .into_iter()
            .find(|session| session.session_id == session_id))
    }

    pub async fn create_session_metadata(
        &self,
        session_id: &str,
        source: &str,
        title: Option<String>,
        project_id: Option<String>,
    ) -> anyhow::Result<ChatSessionSummary> {
        let project_id = normalize_optional_block_text(project_id);
        if let Some(ref pid) = project_id {
            anyhow::ensure!(
                self.get_project(pid).await?.is_some(),
                "project '{pid}' does not exist"
            );
        }
        self.ensure_chat_session(session_id, source).await?;
        let mut session: ChatSessionRecord = self
            .get_state(NS_CHAT_SESSIONS, session_id.as_bytes())?
            .ok_or_else(|| anyhow::anyhow!("session '{session_id}' missing after ensure"))?;
        if let Some(title) = title.map(|raw| normalize_single_line_text(&raw)) {
            session.title = (!title.is_empty()).then_some(title);
        }
        session.project_id = project_id;
        session.updated_at_ts = now_u64();
        self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        self.get_chat_session_summary(session_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("session '{session_id}' missing after metadata write"))
    }

    pub async fn update_session_metadata(
        &self,
        session_id: &str,
        title: Option<Option<String>>,
        project_id: Option<Option<String>>,
    ) -> anyhow::Result<Option<ChatSessionSummary>> {
        if !self.is_chat_session(session_id)? {
            anyhow::bail!("session is owned by persistent work");
        }
        let mut session = match self
            .get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
        {
            Some(record) => record,
            None => {
                let exists_in_turns = self
                    .get_chat_session_summary(session_id)
                    .await?
                    .is_some();
                if !exists_in_turns {
                    return Ok(None);
                }
                self.ensure_chat_session(session_id, "chat").await?;
                self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
                    .ok_or_else(|| anyhow::anyhow!("session '{session_id}' not found"))?
            }
        };
        if let Some(next_project_id) = project_id {
            let normalized = normalize_optional_block_text(next_project_id);
            if let Some(ref pid) = normalized {
                anyhow::ensure!(
                    self.get_project(pid).await?.is_some(),
                    "project '{pid}' does not exist"
                );
            }
            session.project_id = normalized;
        }
        if let Some(next_title) = title {
            session.title = next_title.and_then(|raw| {
                let clean = normalize_single_line_text(&raw);
                (!clean.is_empty()).then_some(clean)
            });
        }
        session.updated_at_ts = now_u64();
        self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        self.get_chat_session_summary(session_id).await
    }

    pub async fn delete_session(&self, session_id: &str) -> anyhow::Result<bool> {
        self.assert_chat_session(session_id)?;
        let record_exists = self
            .get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
            .is_some();
        let summary_exists = if record_exists {
            true
        } else {
            self.get_chat_session_summary(session_id).await?.is_some()
        };
        if !summary_exists {
            return Ok(false);
        }
        self.clear_session_entries_only(session_id).await?;
        self.state.apply(
            NS_CHAT_SESSIONS,
            vec![StateMutation::Delete {
                key: session_id.as_bytes().to_vec(),
                expected_revision: None,
            }],
        )?;
        Ok(true)
    }

    pub async fn truncate_conversation_from(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<usize> {
        self.claim_chat_session(session_id)?;
        let turns = if let Some(context) = self.context() {
            context.conversation(session_id).await?
        } else {
            self.load_conversation_turns(session_id).await?
        };
        let visible_indices: Vec<usize> = turns
            .iter()
            .enumerate()
            .filter(|(_, turn)| turn.disposition == ConversationDisposition::Visible)
            .map(|(index, _)| index)
            .collect();
        let Some(pos) = visible_indices
            .iter()
            .position(|&idx| turns[idx].run_id == run_id)
        else {
            anyhow::bail!("turn '{run_id}' not found in session '{session_id}'");
        };
        let truncated_indices = &visible_indices[pos..];
        let kept_turns: Vec<&ConversationTurnRecord> = visible_indices[..pos]
            .iter()
            .map(|&idx| &turns[idx])
            .collect();

        // Persist native disposition notices before updating cache projections.
        if let Some(context) = self.context() {
            for &idx in truncated_indices {
                context
                    .set_disposition(session_id, &turns[idx].run_id, ConversationDisposition::Undone)
                    .await?;
            }
        }

        let mut mutations = Vec::new();
        for &idx in truncated_indices {
            let mut undone = turns[idx].clone();
            undone.disposition = ConversationDisposition::Undone;
            let turn_key = conversation_turn_key_from_ids(session_id, &undone.run_id);
            let expected_revision = self
                .state
                .get(NS_CONVERSATION_TURNS, &turn_key)?
                .map(|entry| entry.revision);
            mutations.push(NamespacedStateMutation::new(
                NS_CONVERSATION_TURNS,
                StateMutation::Put {
                    key: turn_key,
                    value: serde_json::to_value(undone)?,
                    expected_revision,
                },
            ));
        }

        let prefix = scoped_prefix(session_id);
        let mut existing_messages = self
            .state
            .scan_prefix(NS_CHAT_MESSAGES, &prefix, usize::MAX)?
            .into_iter()
            .map(|entry| (entry.key, entry.revision))
            .collect::<BTreeMap<_, _>>();
        let kept_messages = turns_to_chat_messages(&kept_turns);
        let last_kept_run = kept_turns
            .last()
            .map(|t| t.run_id.as_str())
            .unwrap_or("truncated-empty");
        for (index, message) in kept_messages.iter().enumerate() {
            let mut key = prefix.clone();
            key.extend_from_slice(&(index as u64).to_be_bytes());
            let expected_revision = existing_messages.remove(&key).unwrap_or(0);
            mutations.push(NamespacedStateMutation::new(
                NS_CHAT_MESSAGES,
                StateMutation::Put {
                    key,
                    value: serde_json::to_value(StoredMessage {
                        turn_id: last_kept_run.to_owned(),
                        message: message.clone(),
                    })?,
                    expected_revision: Some(expected_revision),
                },
            ));
        }
        mutations.extend(existing_messages.into_iter().map(|(key, revision)| {
            NamespacedStateMutation::new(
                NS_CHAT_MESSAGES,
                StateMutation::Delete {
                    key,
                    expected_revision: Some(revision),
                },
            )
        }));
        mutations.push(turn_view_changed(session_id));

        self.state.apply_namespaced(mutations)?;

        let existing =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?;
        let now = now_u64();
        let first_user = kept_turns
            .iter()
            .find_map(|turn| conversation_user_text(turn))
            .map(|text| strip_dynamic_context(text).to_owned())
            .unwrap_or_default();
        let last_assistant = kept_turns
            .iter()
            .rev()
            .find_map(|turn| conversation_preview(turn))
            .map(str::to_owned)
            .unwrap_or_default();
        let last_status = kept_turns
            .last()
            .map(|turn| conversation_status_label(turn.status).to_owned())
            .unwrap_or_else(|| "idle".to_owned());
        self.put_state(
            NS_CHAT_SESSIONS,
            session_id.as_bytes(),
            &ChatSessionRecord {
                session_id: session_id.to_owned(),
                title: existing.as_ref().and_then(|s| s.title.clone()),
                project_id: existing.as_ref().and_then(|s| s.project_id.clone()),
                source: existing
                    .as_ref()
                    .map_or_else(|| "chat".to_owned(), |s| s.source.clone()),
                first_user,
                last_assistant,
                last_status,
                turn_count: kept_turns.len(),
                created_at_ts: existing.map_or(now, |s| s.created_at_ts),
                updated_at_ts: now,
            },
        )?;
        Ok(truncated_indices.len())
    }

    pub async fn fork_session(
        &self,
        source_session: &str,
        up_to_run_id: Option<&str>,
        title: Option<String>,
    ) -> anyhow::Result<ChatSessionSummary> {
        let Some(source_summary) = self.get_chat_session_summary(source_session).await? else {
            anyhow::bail!("unknown session '{source_session}'");
        };
        let derived_title = title
            .map(|raw| normalize_single_line_text(&raw))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("{} (Fork)", source_summary.title));
        let new_session_id = uuid::Uuid::new_v4().to_string();

        let copied_turns = if let Some(context) = self.context() {
            let turns = context
                .fork_session_history(source_session, &new_session_id, up_to_run_id)
                .await?;
            for turn in &turns {
                self.cache_conversation_turn(turn)?;
            }
            turns
        } else {
            self.claim_chat_session(&new_session_id)?;
            let source_turns = self.load_conversation_turns(source_session).await?;
            let visible: Vec<&ConversationTurnRecord> = source_turns
                .iter()
                .filter(|turn| turn.disposition == ConversationDisposition::Visible)
                .collect();
            anyhow::ensure!(
                !visible.is_empty(),
                "source session has no visible turns to fork"
            );
            let slice = match up_to_run_id {
                Some(target) => {
                    let idx = visible
                        .iter()
                        .position(|turn| turn.run_id == target)
                        .ok_or_else(|| {
                            anyhow::anyhow!("turn '{target}' not found in visible history")
                        })?;
                    &visible[..=idx]
                }
                None => &visible[..],
            };
            anyhow::ensure!(
                !slice
                    .iter()
                    .any(|turn| turn.status == ConversationStatus::Running),
                "cannot fork while a selected turn is still running"
            );
            let mut out = Vec::with_capacity(slice.len());
            for (index, orig) in slice.iter().enumerate() {
                let mut cloned = (*orig).clone();
                cloned.session_id = new_session_id.clone();
                cloned.run_id = format!("fork-{}-{}", &new_session_id[..8], index);
                self.upsert_conversation_turn(&cloned).await?;
                out.push(cloned);
            }
            out
        };

        let refs: Vec<&ConversationTurnRecord> = copied_turns
            .iter()
            .filter(|turn| turn.disposition == ConversationDisposition::Visible)
            .collect();
        let messages = turns_to_chat_messages(&refs);
        let last_run_id = refs
            .last()
            .map(|t| t.run_id.as_str())
            .unwrap_or("fork-empty");
        self.persist_session_messages(&new_session_id, last_run_id, &messages)
            .await?;

        let now = now_u64();
        let first_user = refs
            .iter()
            .find_map(|turn| conversation_user_text(turn))
            .map(|text| strip_dynamic_context(text).to_owned())
            .unwrap_or_default();
        let last_assistant = refs
            .iter()
            .rev()
            .find_map(|turn| conversation_preview(turn))
            .map(str::to_owned)
            .unwrap_or_default();
        let last_status = refs
            .last()
            .map(|turn| conversation_status_label(turn.status).to_owned())
            .unwrap_or_else(|| "idle".to_owned());
        self.put_state(
            NS_CHAT_SESSIONS,
            new_session_id.as_bytes(),
            &ChatSessionRecord {
                session_id: new_session_id.clone(),
                title: Some(derived_title),
                project_id: source_summary.project_id,
                source: "chat".to_owned(),
                first_user,
                last_assistant,
                last_status,
                turn_count: refs.len(),
                created_at_ts: now,
                updated_at_ts: now,
            },
        )?;
        self.get_chat_session_summary(&new_session_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("forked session missing from store"))
    }

    async fn clear_session_entries_only(&self, session_id: &str) -> anyhow::Result<()> {
        self.claim_chat_session(session_id)?;
        if let Some(context) = self.context() {
            context.clear_session_view(session_id).await?;
        }
        let prefix = scoped_prefix(session_id);
        self.state
            .replace_prefix(NS_CHAT_MESSAGES, &prefix, Vec::new())?;
        self.state
            .replace_prefix(NS_CONVERSATION_TURNS, &prefix, Vec::new())?;

        let chat_turns = self
            .scan_state::<ChatTurnEntry>(NS_CHAT_TURNS)?
            .into_iter()
            .filter(|turn| turn.session_id == session_id)
            .map(|turn| StateMutation::Delete {
                key: turn.turn_id.into_bytes(),
                expected_revision: None,
            })
            .collect();
        self.state.apply(NS_CHAT_TURNS, chat_turns)?;

        let tool_calls = self
            .scan_state::<ToolCallEntry>(NS_TOOL_CALLS)?
            .into_iter()
            .filter(|call| call.session_id == session_id)
            .flat_map(|call| {
                let index_key = turn_tool_call_index_key(&call.turn_id, &call.tool_call_id);
                [
                    NamespacedStateMutation::new(
                        NS_TOOL_CALLS,
                        StateMutation::Delete {
                            key: call.tool_call_id.into_bytes(),
                            expected_revision: None,
                        },
                    ),
                    NamespacedStateMutation::new(
                        NS_TOOL_CALLS_BY_TURN,
                        StateMutation::Delete {
                            key: index_key,
                            expected_revision: None,
                        },
                    ),
                ]
            })
            .collect();
        self.state.apply_namespaced(tool_calls)?;
        Ok(())
    }

    pub(crate) async fn clear_chat_session_data_unchecked(
        &self,
        session_id: &str,
    ) -> anyhow::Result<()> {
        let existing =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?;
        self.clear_session_entries_only(session_id).await?;
        let now = now_u64();
        self.put_state(
            NS_CHAT_SESSIONS,
            session_id.as_bytes(),
            &ChatSessionRecord {
                session_id: session_id.to_string(),
                title: existing.as_ref().and_then(|s| s.title.clone()),
                project_id: existing.as_ref().and_then(|s| s.project_id.clone()),
                source: existing
                    .as_ref()
                    .map_or_else(|| "chat".to_string(), |s| s.source.clone()),
                first_user: String::new(),
                last_assistant: String::new(),
                last_status: "idle".to_string(),
                turn_count: 0,
                created_at_ts: existing.map_or(now, |s| s.created_at_ts),
                updated_at_ts: now,
            },
        )
    }

    pub(crate) async fn interrupt_running_conversation_turns(
        &self,
        error: &str,
    ) -> anyhow::Result<usize> {
        let mut interrupted = 0;
        for mut turn in self.scan_state::<ConversationTurnRecord>(NS_CONVERSATION_TURNS)? {
            if turn.status != ConversationStatus::Running
                || crate::harness::ledger::AttemptLedger::preserve_run(&self.state, &turn.run_id)?
            {
                continue;
            }
            let now = now_u64();
            turn.status = ConversationStatus::Interrupted;
            turn.completed_at_ts = Some(now);
            turn.error = Some(error.to_string());
            for item in &mut turn.items {
                if item.status == ConversationStatus::Running {
                    item.status = ConversationStatus::Interrupted;
                    item.completed_at_ts = Some(now);
                    item.revision = item.revision.saturating_add(1);
                }
            }
            self.upsert_conversation_turn(&turn).await?;
            interrupted += 1;
        }
        Ok(interrupted)
    }

    pub async fn upsert_mcp_statuses(
        &self,
        statuses: &[McpConnectionStatus],
    ) -> anyhow::Result<()> {
        for status in statuses {
            self.state.put(
                NS_MCP_SERVERS,
                status.server_name.as_bytes(),
                json!({
                    "serverName": status.server_name,
                    "connected": status.connected,
                    "error": status.error,
                    "toolCount": status.tool_count,
                    "updatedAtTs": chrono::Utc::now().timestamp_millis(),
                }),
            )?;
        }
        Ok(())
    }

    pub async fn upsert_mcp_tools(&self, tools: &[McpToolInfo]) -> anyhow::Result<()> {
        for tool in tools {
            self.state.put(
                NS_MCP_TOOLS,
                tool.qualified_name.as_bytes(),
                json!({
                    "qualifiedName": tool.qualified_name,
                    "serverName": tool.server_name,
                    "toolName": tool.tool_name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                    "updatedAtTs": chrono::Utc::now().timestamp_millis(),
                }),
            )?;
        }
        Ok(())
    }

    pub async fn upsert_skill_packages(&self, packages: &[SkillPackage]) -> anyhow::Result<()> {
        for package in packages {
            self.put_state(NS_SKILLS, package.id.as_bytes(), package)?;
        }
        Ok(())
    }

    pub(crate) fn put_state<T: Serialize>(
        &self,
        namespace: &str,
        key: &[u8],
        value: &T,
    ) -> anyhow::Result<()> {
        self.state
            .put(namespace, key, serde_json::to_value(value)?)?;
        Ok(())
    }

    pub(crate) fn get_state<T: DeserializeOwned>(
        &self,
        namespace: &str,
        key: &[u8],
    ) -> anyhow::Result<Option<T>> {
        self.state
            .get(namespace, key)?
            .map(|entry| serde_json::from_value(entry.value))
            .transpose()
            .map_err(Into::into)
    }

    pub(crate) fn scan_state<T: DeserializeOwned>(
        &self,
        namespace: &str,
    ) -> anyhow::Result<Vec<T>> {
        self.scan_state_prefix(namespace, [])
    }

    pub(crate) fn scan_state_prefix<T: DeserializeOwned>(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
    ) -> anyhow::Result<Vec<T>> {
        self.scan_state_prefix_limit(namespace, prefix, usize::MAX)
    }

    pub(crate) fn scan_state_prefix_limit<T: DeserializeOwned>(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
        limit: usize,
    ) -> anyhow::Result<Vec<T>> {
        self.state
            .scan_prefix(namespace, prefix, limit)?
            .into_iter()
            .map(|entry| serde_json::from_value(entry.value))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}

/// The entry revision advances in the very same commit as the turn status.
fn turn_view_changed(session: &str) -> NamespacedStateMutation {
    NamespacedStateMutation::new(
        "runtime.session_view_revision",
        StateMutation::Put {
            key: session.as_bytes().to_vec(),
            value: Value::Null,
            expected_revision: None,
        },
    )
}
fn scoped_prefix(scope: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(4 + scope.len());
    key.extend_from_slice(&(scope.len() as u32).to_be_bytes());
    key.extend_from_slice(scope.as_bytes());
    key
}

fn turn_tool_call_index_key(turn_id: &str, tool_call_id: &str) -> Vec<u8> {
    let mut key = scoped_prefix(turn_id);
    key.extend_from_slice(tool_call_id.as_bytes());
    key
}

fn state_identity(state: &StateStore) -> usize {
    std::ptr::from_ref(state) as usize
}

fn terminal_tool_outcome_ids_from_state(
    state: &StateStore,
    turn_id: &str,
) -> anyhow::Result<Vec<String>> {
    let mut calls = Vec::new();
    for index in state.scan_prefix(NS_TOOL_CALLS_BY_TURN, scoped_prefix(turn_id), usize::MAX)? {
        let tool_call_id: String = serde_json::from_value(index.value)?;
        let Some(entry) = state.get(NS_TOOL_CALLS, tool_call_id.as_bytes())? else {
            continue;
        };
        let call: ToolCallEntry = serde_json::from_value(entry.value)?;
        if call.turn_id == turn_id && call.outcome.is_some() {
            calls.push(call);
        }
    }
    calls.sort_by(|left, right| {
        (left.started_at_ts, left.tool_call_id.as_str())
            .cmp(&(right.started_at_ts, right.tool_call_id.as_str()))
    });
    Ok(calls.into_iter().map(|call| call.tool_call_id).collect())
}

fn runtime_run(state: &StateStore, run_id: &str) -> anyhow::Result<Option<RunRecord>> {
    state
        .get(NS_RUNS, run_id.as_bytes())?
        .map(|entry| serde_json::from_value(entry.value).map_err(Into::into))
        .transpose()
}

fn conversation_entry(
    state: &StateStore,
    session_id: &str,
    run_id: &str,
) -> anyhow::Result<Option<(StateEntry, ConversationTurnRecord)>> {
    let key = conversation_turn_key_from_ids(session_id, run_id);
    state
        .get(NS_CONVERSATION_TURNS, key)?
        .map(|entry| {
            let turn: ConversationTurnRecord = serde_json::from_value(entry.value.clone())?;
            anyhow::ensure!(
                turn.session_id == session_id && turn.run_id == run_id,
                "canonical conversation identity does not match its durable key"
            );
            Ok((entry, turn))
        })
        .transpose()
}

fn conversation_text_bytes(content: &ConversationItemContent) -> anyhow::Result<Vec<u8>> {
    match content {
        ConversationItemContent::UserMessage { text, .. }
        | ConversationItemContent::AssistantMessage { text } => Ok(text.as_bytes().to_vec()),
        _ => anyhow::bail!("only user or assistant messages can back text evidence"),
    }
}

fn recovered_terminal_status(
    run: Option<&RunRecord>,
    turn: &ConversationTurnRecord,
) -> Option<ConversationStatus> {
    if let Some(run) = run {
        return match run.status {
            RunStatus::Running => {
                (turn.status != ConversationStatus::Running).then_some(turn.status)
            }
            RunStatus::Completed => Some(ConversationStatus::Completed),
            RunStatus::Failed => Some(ConversationStatus::Failed),
            RunStatus::Cancelled => Some(ConversationStatus::Cancelled),
            RunStatus::Interrupted => Some(ConversationStatus::Interrupted),
        };
    }
    (turn.status != ConversationStatus::Running).then_some(turn.status)
}

fn finalize_recovered_conversation(
    turn: &mut ConversationTurnRecord,
    status: ConversationStatus,
    completed_at_ts: Option<u64>,
    error: Option<String>,
) {
    let completed_at_ts = completed_at_ts
        .or(turn.completed_at_ts)
        .unwrap_or_else(now_u64);
    turn.status = status;
    turn.completed_at_ts = Some(completed_at_ts);
    turn.elapsed_ms = Some(completed_at_ts.saturating_sub(turn.started_at_ts));
    turn.error = match status {
        ConversationStatus::Completed => None,
        ConversationStatus::Failed
        | ConversationStatus::Cancelled
        | ConversationStatus::Interrupted => error.or_else(|| Some("turn terminated".to_string())),
        ConversationStatus::Running => None,
    };
    for item in &mut turn.items {
        if item.status == ConversationStatus::Running {
            item.status = status;
            item.completed_at_ts = Some(completed_at_ts);
            item.revision = item.revision.saturating_add(1);
        }
    }
}

fn conversation_turn_key(turn: &ConversationTurnRecord) -> Vec<u8> {
    conversation_turn_key_from_ids(&turn.session_id, &turn.run_id)
}

fn conversation_turn_key_from_ids(session_id: &str, run_id: &str) -> Vec<u8> {
    let mut key = scoped_prefix(session_id);
    key.extend_from_slice(&(run_id.len() as u32).to_be_bytes());
    key.extend_from_slice(run_id.as_bytes());
    key
}

fn conversation_user_text(turn: &ConversationTurnRecord) -> Option<&str> {
    turn.items.iter().find_map(|item| match &item.content {
        ConversationItemContent::UserMessage { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

fn conversation_preview(turn: &ConversationTurnRecord) -> Option<&str> {
    turn.items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            ConversationItemContent::AssistantMessage { text }
            | ConversationItemContent::Command { output: text, .. }
                if !text.trim().is_empty() =>
            {
                Some(text.as_str())
            }
            ConversationItemContent::ToolCall { summary, .. } if !summary.trim().is_empty() => {
                Some(summary.as_str())
            }
            ConversationItemContent::Workflow { output, .. } => output.as_str(),
            ConversationItemContent::Notice { text, .. } if !text.trim().is_empty() => {
                Some(text.as_str())
            }
            _ => None,
        })
        .or_else(|| conversation_user_text(turn))
}

fn conversation_status_label(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::Running => "running",
        ConversationStatus::Completed => "completed",
        ConversationStatus::Failed => "failed",
        ConversationStatus::Cancelled => "cancelled",
        ConversationStatus::Interrupted => "interrupted",
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn normalize_single_line_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_optional_block_text(text: Option<String>) -> Option<String> {
    text.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn normalize_project_workspace_root(root: Option<String>) -> anyhow::Result<Option<String>> {
    match normalize_optional_block_text(root) {
        Some(raw) => {
            let canonical = plugin_config::validate_workspace_root(&raw)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(Some(canonical.to_string_lossy().into_owned()))
        }
        None => Ok(None),
    }
}

fn turns_to_chat_messages(turns: &[&ConversationTurnRecord]) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    for turn in turns {
        for item in &turn.items {
            match &item.content {
                ConversationItemContent::UserMessage { text, .. } if !text.is_empty() => {
                    messages.push(ChatMessage::User(text.clone()));
                }
                ConversationItemContent::AssistantMessage { text } if !text.is_empty() => {
                    messages.push(ChatMessage::Assistant(text.clone()));
                }
                _ => {}
            }
        }
    }
    messages
}

fn strip_dynamic_context(text: &str) -> &str {
    if text.starts_with("Context:\n") {
        text.split_once("\n\n")
            .map(|(_, content)| content.trim())
            .unwrap_or(text.trim())
    } else {
        text.trim()
    }
}

#[cfg(test)]
mod tests {
    use mmdb::{NamespacedStateMutation, StateMutation};

    use crate::runtime::conversation::{
        ConversationItemContent, ConversationItemRecord, ConversationStatus, ConversationTurnRecord,
    };
    use crate::runtime::run::RunKind;
    use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolOutcome};

    use super::{
        scoped_prefix, RecoverBeginSource, RecoveredTerminalStatus, RuntimeSourceKind,
        RuntimeStore, NS_CONVERSATION_TURNS, NS_TOOL_CALLS,
    };

    #[tokio::test]
    async fn runtime_records_reopen_from_a_standalone_state_store() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime");

        let store = RuntimeStore::open(&path).unwrap();
        store
            .ensure_chat_session("session-1", "chat")
            .await
            .unwrap();
        drop(store);

        let reopened = RuntimeStore::open(&path).unwrap();
        let sessions = reopened.list_chat_sessions(10).await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "session-1");
        assert_eq!(sessions[0].source, "chat");
    }

    #[tokio::test]
    async fn terminal_tool_receipt_reopens_with_exact_contract_and_outcome() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime");
        let contract = ToolEffectContract::idempotent_write()
            .with_idempotency_key_support()
            .with_reconciliation_support();
        let memory_exposure = MemoryExposureContract::json_pointers(
            vec!["/title".into()],
            vec!["/eventId".into()],
            vec!["/code".into()],
            512,
        )
        .unwrap();

        let store = RuntimeStore::open(&path).unwrap();
        store
            .record_tool_call_start_with_memory_exposure(
                "session-1",
                "turn-1",
                "call-1",
                "calendar.create",
                &serde_json::json!({"title": "Lunch"}),
                contract,
                memory_exposure.clone(),
            )
            .await
            .unwrap();
        store
            .record_tool_call_end(
                "call-1",
                r#"{"error":"connection reset"}"#,
                ToolOutcome::EffectUnknown,
                Some("connection reset"),
            )
            .await
            .unwrap();
        store
            .record_tool_call_start(
                "session-1",
                "turn-1",
                "call-running",
                "calendar.create",
                &serde_json::json!({"title": "Dinner"}),
                contract,
            )
            .await
            .unwrap();
        store
            .state()
            .put(
                NS_TOOL_CALLS,
                b"unrelated-corrupt-record",
                serde_json::json!({"not": "a tool call"}),
            )
            .unwrap();
        drop(store);

        let reopened = RuntimeStore::open(&path).unwrap();
        let receipt = reopened.get_tool_call("call-1").await.unwrap().unwrap();
        assert_eq!(receipt.effect_contract, contract);
        assert_eq!(receipt.memory_exposure, memory_exposure);
        assert_eq!(receipt.outcome, Some(ToolOutcome::EffectUnknown));
        assert_eq!(receipt.status, "failed");
        assert!(receipt.completed_at_ts.is_some());
        assert_eq!(
            reopened.terminal_tool_outcome_ids("turn-1").await.unwrap(),
            vec!["call-1"]
        );
    }

    #[tokio::test]
    async fn terminal_memory_commit_atomically_composes_conversation_and_outbox() {
        let temp = tempfile::tempdir().unwrap();
        let store = RuntimeStore::open(temp.path().join("runtime")).unwrap();

        let mut turn =
            ConversationTurnRecord::new("session-1", "run-1", RunKind::Chat, "Remember tea");
        store.upsert_conversation_turn(&turn).await.unwrap();
        turn.status = ConversationStatus::Completed;
        turn.completed_at_ts = Some(1);

        RuntimeStore::commit_terminal_memory(
            store.state(),
            store.terminal_conversation_commit(&turn).unwrap(),
            vec![NamespacedStateMutation::new(
                "assistant_memory.outbox.test",
                StateMutation::Put {
                    key: b"run-1".to_vec(),
                    value: serde_json::json!({"state": "pending"}),
                    expected_revision: Some(0),
                },
            )],
        )
        .unwrap();

        let persisted = store
            .get_conversation_turn("session-1", "run-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.status, ConversationStatus::Completed);
        assert_eq!(
            store
                .state()
                .get("assistant_memory.outbox.test", b"run-1")
                .unwrap()
                .unwrap()
                .value,
            serde_json::json!({"state": "pending"})
        );

        let mut conflicted =
            ConversationTurnRecord::new("session-1", "run-2", RunKind::Chat, "Remember coffee");
        store.upsert_conversation_turn(&conflicted).await.unwrap();
        store
            .state()
            .put(
                "assistant_memory.outbox.test",
                b"run-2",
                serde_json::json!({"state": "already-present"}),
            )
            .unwrap();
        conflicted.status = ConversationStatus::Failed;
        conflicted.completed_at_ts = Some(2);
        let error = RuntimeStore::commit_terminal_memory(
            store.state(),
            store.terminal_conversation_commit(&conflicted).unwrap(),
            vec![NamespacedStateMutation::new(
                "assistant_memory.outbox.test",
                StateMutation::Put {
                    key: b"run-2".to_vec(),
                    value: serde_json::json!({"state": "replacement"}),
                    expected_revision: Some(0),
                },
            )],
        )
        .unwrap_err();
        assert!(error.to_string().contains("revision conflict"));
        assert_eq!(
            store
                .get_conversation_turn("session-1", "run-2")
                .await
                .unwrap()
                .unwrap()
                .status,
            ConversationStatus::Running
        );
    }

    #[tokio::test]
    async fn recovered_terminal_turn_is_runtime_neutral_and_uses_the_turn_index() {
        let temp = tempfile::tempdir().unwrap();
        let store = RuntimeStore::open(temp.path().join("runtime")).unwrap();
        let mut turn =
            ConversationTurnRecord::new("session-1", "run-1", RunKind::Chat, "Remember tea");
        turn.status = ConversationStatus::Interrupted;
        turn.completed_at_ts = Some(42);
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "assistant-1".to_string(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Interrupted,
            started_at_ts: 40,
            completed_at_ts: Some(42),
            content: ConversationItemContent::AssistantMessage {
                text: "I will remember".to_string(),
            },
        });
        store.upsert_conversation_turn(&turn).await.unwrap();
        let mut unrelated_conversation_key = scoped_prefix("session-1");
        unrelated_conversation_key.push(0);
        store
            .state()
            .put(
                NS_CONVERSATION_TURNS,
                unrelated_conversation_key,
                serde_json::json!({"not": "a conversation"}),
            )
            .unwrap();
        store
            .record_tool_call_start(
                "session-1",
                "run-1",
                "call-1",
                "calendar.create",
                &serde_json::json!({"title": "Lunch"}),
                ToolEffectContract::idempotent_write(),
            )
            .await
            .unwrap();
        store
            .record_tool_call_end(
                "call-1",
                r#"{"eventId":"evt-1"}"#,
                ToolOutcome::Succeeded,
                None,
            )
            .await
            .unwrap();
        store
            .state()
            .put(
                NS_TOOL_CALLS,
                b"unrelated-corrupt-record",
                serde_json::json!({"not": "a tool call"}),
            )
            .unwrap();

        let begin =
            RuntimeStore::recover_begin_source(store.state(), "session-1", "run-1").unwrap();
        let RecoverBeginSource::Ready { user_text, source } = begin else {
            panic!("terminal turn has a canonical begin source");
        };
        assert_eq!(user_text, "Remember tea");
        assert_eq!(source.bytes, b"Remember tea");
        assert!(matches!(
            source.source,
            RuntimeSourceKind::ConversationItem { .. }
        ));
        let assistant =
            RuntimeStore::conversation_source(store.state(), "session-1", "run-1", "assistant-1")
                .unwrap()
                .expect("assistant source");
        assert_eq!(assistant.bytes, b"I will remember");
        let tool = RuntimeStore::tool_source(store.state(), "session-1", "run-1", "call-1")
            .unwrap()
            .expect("terminal tool source");
        assert_eq!(
            RuntimeStore::resolve_source(
                store.state(),
                &tool.session_id,
                &tool.run_id,
                tool.observed_state_revision,
                &tool.source,
            )
            .unwrap(),
            tool.bytes
        );

        let recovered = RuntimeStore::recover_terminal_turn(store.state(), "session-1", "run-1")
            .unwrap()
            .expect("terminal conversation is recoverable");

        assert_eq!(recovered.status, RecoveredTerminalStatus::Interrupted);
        assert_eq!(recovered.committed_assistant_message_id, None);
        assert!(recovered.model_started);
        assert_eq!(recovered.tool_outcome_ids, ["call-1"]);
    }

    #[tokio::test]
    async fn project_crud_and_session_metadata_preserve_title_and_unassign_on_delete() {
        let temp = tempfile::tempdir().unwrap();
        let store = RuntimeStore::open(temp.path().join("runtime")).unwrap();
        let ws = tempfile::tempdir().unwrap();

        assert!(store.create_project("   ", None, None).await.is_err());
        assert!(store
            .create_project("Bad Root", Some("/".to_string()), None)
            .await
            .is_err());

        let created = store
            .create_project(
                "  Paris   Trip  ",
                Some(ws.path().to_string_lossy().into_owned()),
                Some("  Prefer trains and walkable neighborhoods  ".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(created.name, "Paris Trip");
        assert!(created.workspace_root.is_some());
        assert_eq!(
            created.instructions.as_deref(),
            Some("Prefer trains and walkable neighborhoods")
        );

        let updated = store
            .update_project(
                &created.id,
                Some("France 2026".to_string()),
                None,
                Some(Some("Updated notes".to_string())),
            )
            .await
            .unwrap()
            .expect("project exists");
        assert_eq!(updated.name, "France 2026");
        assert_eq!(updated.instructions.as_deref(), Some("Updated notes"));

        let summary = store
            .create_session_metadata(
                "sess-proj-1",
                "chat",
                Some("Custom Itinerary Title".to_string()),
                Some(created.id.clone()),
            )
            .await
            .unwrap();
        assert_eq!(summary.title, "Custom Itinerary Title");
        assert_eq!(summary.project_id.as_deref(), Some(created.id.as_str()));

        let turn = ConversationTurnRecord::new(
            "sess-proj-1",
            "run-1",
            RunKind::Chat,
            "Build a three day plan",
        );
        store.upsert_conversation_turn(&turn).await.unwrap();
        let listed = store.list_chat_sessions(10).await.unwrap();
        let found = listed
            .iter()
            .find(|s| s.session_id == "sess-proj-1")
            .expect("session listed");
        assert_eq!(found.title, "Custom Itinerary Title");
        assert_eq!(found.project_id.as_deref(), Some(created.id.as_str()));

        store
            .clear_chat_session_data_unchecked("sess-proj-1")
            .await
            .unwrap();
        let after_clear = store
            .get_chat_session_summary("sess-proj-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_clear.title, "Custom Itinerary Title");
        assert_eq!(after_clear.project_id.as_deref(), Some(created.id.as_str()));

        assert!(store.delete_project(&created.id).await.unwrap());
        assert!(store.list_projects().await.unwrap().is_empty());
        let unassigned = store
            .get_chat_session_summary("sess-proj-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unassigned.project_id, None);

        assert!(store.delete_session("sess-proj-1").await.unwrap());
        assert!(!store.delete_session("sess-proj-1").await.unwrap());
        assert!(store
            .get_chat_session_summary("sess-proj-1")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn truncate_from_and_fork_session_isolate_histories() {
        let temp = tempfile::tempdir().unwrap();
        let store = RuntimeStore::open(temp.path().join("runtime")).unwrap();
        let proj = store
            .create_project("Notebook", None, None)
            .await
            .unwrap();
        store
            .create_session_metadata(
                "sess-src",
                "chat",
                Some("Original Thread".to_string()),
                Some(proj.id.clone()),
            )
            .await
            .unwrap();

        let mut t1 = ConversationTurnRecord::new("sess-src", "run-1", RunKind::Chat, "First question");
        t1.status = ConversationStatus::Completed;
        t1.completed_at_ts = Some(10);
        t1.items.push(ConversationItemRecord {
            source: None,
            item_id: "run-1:1".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 9,
            completed_at_ts: Some(10),
            content: ConversationItemContent::AssistantMessage {
                text: "First answer".into(),
            },
        });
        let mut t2 = ConversationTurnRecord::new("sess-src", "run-2", RunKind::Chat, "Second question");
        t2.status = ConversationStatus::Completed;
        t2.completed_at_ts = Some(20);
        t2.items.push(ConversationItemRecord {
            source: None,
            item_id: "run-2:1".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 19,
            completed_at_ts: Some(20),
            content: ConversationItemContent::AssistantMessage {
                text: "Second answer".into(),
            },
        });
        store.upsert_conversation_turn(&t1).await.unwrap();
        store.upsert_conversation_turn(&t2).await.unwrap();

        let forked = store
            .fork_session("sess-src", Some("run-1"), None)
            .await
            .unwrap();
        assert_eq!(forked.title, "Original Thread (Fork)");
        assert_eq!(forked.project_id.as_deref(), Some(proj.id.as_str()));
        let forked_turns = store.load_conversation_turns(&forked.session_id).await.unwrap();
        assert_eq!(forked_turns.len(), 1);
        assert_eq!(forked_turns[0].items.len(), 2);

        let removed = store
            .truncate_conversation_from("sess-src", "run-2")
            .await
            .unwrap();
        assert_eq!(removed, 1);
        let src_visible: Vec<_> = store
            .load_conversation_turns("sess-src")
            .await
            .unwrap()
            .into_iter()
            .filter(|t| {
                t.disposition == crate::runtime::conversation::ConversationDisposition::Visible
            })
            .collect();
        assert_eq!(src_visible.len(), 1);
        assert_eq!(src_visible[0].run_id, "run-1");
        assert_eq!(
            store
                .load_conversation_turns(&forked.session_id)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}

#[async_trait::async_trait]
impl miumiu_contracts::log::RunLog for RuntimeStore {
    async fn recent_turns(&self, limit: usize) -> anyhow::Result<Vec<ChatTurnEntry>> {
        self.list_recent_turns(limit.min(1_000)).await
    }
    async fn recent_tool_calls(&self, limit: usize) -> anyhow::Result<Vec<ToolCallEntry>> {
        self.list_recent_tool_calls(limit.min(1_000)).await
    }
}
