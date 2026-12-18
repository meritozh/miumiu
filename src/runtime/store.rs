use std::path::Path;
use std::sync::Arc;

use mmdb::{NamespacedStateMutation, StateEntry, StateMutation, StateStore, StoreFormatDescriptor};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::conversation::{
    ConversationDisposition, ConversationItemContent, ConversationStatus, ConversationTurnRecord,
};
use crate::runtime::run::{RunKind, RunRecord};
use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolOutcome};

pub(crate) const RUNTIME_STORE_FORMAT_ID: &str = "miumiu-runtime-v2";

pub fn runtime_store_format() -> StoreFormatDescriptor {
    StoreFormatDescriptor::new(RUNTIME_STORE_FORMAT_ID)
        .expect("the MiuMiu runtime store format identifier is static and valid")
}

pub(crate) fn open_state_store(path: impl AsRef<Path>) -> anyhow::Result<StateStore> {
    Ok(StateStore::open_path(path, 0, &runtime_store_format())?)
}

const NS_CHAT_SESSIONS: &str = "runtime.chat_sessions";
const NS_WORK_SESSIONS: &str = "runtime.work_sessions";
const NS_TOOL_CALLS: &str = "runtime.tool_calls";
const NS_TOOL_CALLS_BY_TURN: &str = "runtime.tool_calls_by_turn";
const NS_CONVERSATION_TURNS: &str = "runtime.conversation_turns";
const NS_RUNS: &str = "runtime.runs";
const NS_PROJECTS: &str = "runtime.projects";

pub use crate::runtime::run::ToolCallEntry;
pub(crate) use crate::runtime::run::ToolReceiptFact;
pub use miumiu_contracts::log::ChatTurnEntry;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuntimeSourceKind {
    ConversationItem { item_id: String, item_revision: u64 },
    ToolCall { tool_call_id: String },
}

/// A conversation item as an evidence pin would bind it. Only tests pin
/// evidence now (see `memory::sources::test_support`).
#[cfg(test)]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RuntimeSourceSnapshot {
    pub(crate) session_id: String,
    pub(crate) run_id: String,
    pub(crate) observed_state_revision: u64,
    pub(crate) source: RuntimeSourceKind,
    pub(crate) bytes: Vec<u8>,
}

#[cfg(test)]
impl std::fmt::Debug for RuntimeSourceSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeSourceSnapshot")
            .field("session_id", &self.session_id)
            .field("run_id", &self.run_id)
            .field("observed_state_revision", &self.observed_state_revision)
            .field("source", &self.source)
            .field("bytes", &format_args!("[redacted; {} bytes]", self.bytes.len()))
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatSessionRecord {
    session_id: String,
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    source: String,
    created_at_ts: u64,
    updated_at_ts: u64,
}

#[derive(Clone)]
pub struct RuntimeStore {
    state: Arc<StateStore>,
    context: Arc<std::sync::RwLock<std::sync::Weak<crate::runtime::context::ContextCoordinator>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "purpose", rename_all = "snake_case")]
pub(crate) enum InternalSessionPurpose {
    WorkContent { work_id: miumiu_core::WorkId },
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

    pub(crate) fn attach_context(&self, context: &Arc<crate::runtime::context::ContextCoordinator>) {
        *self.context.write().expect("context attachment lock poisoned") = Arc::downgrade(context);
    }

    pub(crate) fn context(&self) -> Option<Arc<crate::runtime::context::ContextCoordinator>> {
        self.context.read().expect("context attachment lock poisoned").upgrade()
    }

    /// The coordinator that owns conversation history; every conversation read goes through it.
    fn history(&self) -> anyhow::Result<Arc<crate::runtime::context::ContextCoordinator>> {
        self.context()
            .ok_or_else(|| anyhow::anyhow!("conversation history is not attached to the runtime store"))
    }

    pub(crate) fn state(&self) -> &StateStore {
        &self.state
    }

    pub(crate) fn shared_state(&self) -> Arc<StateStore> {
        Arc::clone(&self.state)
    }

    pub(crate) fn invalidate_context_projections(&self) -> anyhow::Result<()> {
        for namespace in [NS_CONVERSATION_TURNS, NS_CHAT_SESSIONS] {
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

    #[cfg(test)]
    pub(crate) fn conversation_source(
        state: &StateStore,
        session_id: &str,
        run_id: &str,
        item_id: &str,
    ) -> anyhow::Result<Option<RuntimeSourceSnapshot>> {
        let Some((entry, turn)) = conversation_entry(state, session_id, run_id)? else {
            return Ok(None);
        };
        let Some(item) = turn.items.iter().find(|i| i.item_id == item_id) else {
            return Ok(None);
        };
        Ok(Some(RuntimeSourceSnapshot {
            session_id: turn.session_id,
            run_id: turn.run_id,
            observed_state_revision: entry.revision,
            source: RuntimeSourceKind::ConversationItem {
                item_id: item.item_id.clone(),
                item_revision: item.revision,
            },
            bytes: conversation_text_bytes(&item.content)?,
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
            RuntimeSourceKind::ConversationItem { item_id, item_revision } => {
                let (entry, turn) = conversation_entry(state, session_id, run_id)?
                    .ok_or_else(|| anyhow::anyhow!("canonical conversation source is unavailable"))?;
                anyhow::ensure!(
                    entry.revision >= observed_state_revision,
                    "canonical conversation revision moved backwards"
                );
                let item = turn
                    .items
                    .iter()
                    .find(|i| i.item_id == *item_id)
                    .ok_or_else(|| anyhow::anyhow!("canonical conversation item is unavailable"))?;
                anyhow::ensure!(
                    item.revision == *item_revision,
                    "canonical conversation item revision no longer matches its evidence pin"
                );
                conversation_text_bytes(&item.content)
            }
            RuntimeSourceKind::ToolCall { tool_call_id } => {
                let (entry, call) = tool_entry(state, session_id, run_id, tool_call_id, "evidence pin")?
                    .ok_or_else(|| anyhow::anyhow!("canonical tool-call source is unavailable"))?;
                anyhow::ensure!(
                    entry.revision == observed_state_revision,
                    "canonical tool-call revision no longer matches its evidence pin"
                );
                Ok(serde_json::to_vec(&call)?)
            }
        }
    }

    pub(crate) fn work_session_owner(&self, session_id: &str) -> anyhow::Result<Option<miumiu_core::WorkId>> {
        Ok(self
            .state
            .get(NS_WORK_SESSIONS, session_id)?
            .map(|e| serde_json::from_value::<Option<SessionOwner>>(e.value))
            .transpose()?
            .flatten()
            .and_then(|owner| match owner {
                SessionOwner::Work(id) => Some(id),
                SessionOwner::Internal(_) => None,
            }))
    }

    pub(crate) fn is_chat_session(&self, session_id: &str) -> anyhow::Result<bool> {
        Ok(self.state.get(NS_WORK_SESSIONS, session_id)?.is_none_or(|e| e.value.is_null()))
    }

    pub(crate) fn assert_chat_session(&self, session_id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(self.is_chat_session(session_id)?, "session is owned by persistent work");
        Ok(())
    }

    pub(crate) fn claim_chat_session(&self, session_id: &str) -> anyhow::Result<()> {
        self.claim_work_session_owner(session_id, Value::Null, false)
    }

    pub(crate) fn claim_internal_session(
        &self,
        session_id: &str,
        purpose: InternalSessionPurpose,
    ) -> anyhow::Result<()> {
        self.claim_work_session_owner(session_id, serde_json::to_value(&purpose)?, true)
    }

    fn claim_work_session_owner(
        &self,
        session_id: &str,
        expected_value: Value,
        forbid_existing_chat: bool,
    ) -> anyhow::Result<()> {
        if let Some(entry) = self.state.get(NS_WORK_SESSIONS, session_id)? {
            anyhow::ensure!(entry.value == expected_value, "session already has another owner");
        } else {
            if forbid_existing_chat {
                anyhow::ensure!(
                    self.state.get(NS_CHAT_SESSIONS, session_id)?.is_none(),
                    "session already belongs to chat"
                );
            }
            match self.state.apply(
                NS_WORK_SESSIONS,
                vec![StateMutation::Put {
                    key: session_id.as_bytes().to_vec(),
                    value: expected_value.clone(),
                    expected_revision: Some(0),
                }],
            ) {
                Ok(()) => {}
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => anyhow::ensure!(
                    self.state.get(NS_WORK_SESSIONS, session_id)?.is_some_and(|e| e.value == expected_value),
                    "session ownership changed"
                ),
                Err(e) => return Err(e.into()),
            }
        }
        self.state.confirm_durable()?;
        Ok(())
    }

    pub(crate) fn internal_session(&self, purpose: InternalSessionPurpose) -> anyhow::Result<String> {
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
                    NS_WORK_SESSIONS,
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

    /// Creates the chat session record when it is missing; an existing record is left as is.
    pub async fn ensure_chat_session(&self, session_id: &str, source: &str) -> anyhow::Result<()> {
        self.claim_chat_session(session_id)?;
        if self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?.is_some() {
            return Ok(());
        }
        let now = now_u64();
        self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &ChatSessionRecord {
            session_id: session_id.to_string(),
            title: None,
            project_id: None,
            source: source.to_string(),
            created_at_ts: now,
            updated_at_ts: now,
        })
    }

    /// Records activity in a chat session: creates the record when missing and moves
    /// `updated_at_ts`, which orders the session list, to now.
    pub async fn record_chat_activity(&self, session_id: &str) -> anyhow::Result<()> {
        self.ensure_chat_session(session_id, "chat").await?;
        let mut session = self
            .get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
            .ok_or_else(|| anyhow::anyhow!("session '{session_id}' missing after ensure"))?;
        session.updated_at_ts = now_u64();
        self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)
    }

    pub async fn commit_session_undo(&self, session_id: &str, run_id: &str) -> anyhow::Result<bool> {
        self.claim_chat_session(session_id)?;
        let visible = self
            .get_conversation_turn(session_id, run_id)
            .await?
            .is_some_and(|turn| turn.disposition == ConversationDisposition::Visible);
        if visible {
            self.history()?
                .set_disposition(session_id, run_id, ConversationDisposition::Undone)
                .await?;
        }
        Ok(visible)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_tool_call_start(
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
            .map(|e| serde_json::from_value::<ToolCallEntry>(e.value.clone()))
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
            started_at_ts: existing.as_ref().map_or_else(now_u64, |c| c.started_at_ts),
            completed_at_ts: None,
        };
        let index_key = turn_tool_call_index_key(turn_id, tool_call_id);
        let index_entry = self.state.get(NS_TOOL_CALLS_BY_TURN, &index_key)?;
        self.state.apply_namespaced(vec![
            NamespacedStateMutation::new(
                NS_TOOL_CALLS,
                StateMutation::Put {
                    key: tool_call_id.as_bytes().to_vec(),
                    value: serde_json::to_value(call)?,
                    expected_revision: Some(if allow_replace {
                        existing_entry.as_ref().map_or(0, |e| e.revision)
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
                    expected_revision: Some(index_entry.as_ref().map_or(0, |e| e.revision)),
                },
            ),
        ])?;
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
        call.status = if outcome.is_success() { "completed" } else { "failed" }.to_string();
        call.outcome = Some(outcome);
        call.error = error.map(str::to_string);
        call.completed_at_ts = Some(now_u64());
        self.state.apply_namespaced(vec![NamespacedStateMutation::new(
            NS_TOOL_CALLS,
            StateMutation::Put {
                key: tool_call_id.as_bytes().to_vec(),
                value: serde_json::to_value(call)?,
                expected_revision: Some(entry.revision),
            },
        )])?;
        Ok(())
    }

    pub async fn list_recent_turns(&self, limit: usize) -> anyhow::Result<Vec<ChatTurnEntry>> {
        let mut turns: Vec<_> = self
            .scan_state::<RunRecord>(NS_RUNS)?
            .into_iter()
            .filter(|run| run.kind == RunKind::Chat)
            .map(|run| ChatTurnEntry {
                turn_id: run.run_id,
                session_id: run.session_id,
                status: run.status.legacy_status().to_string(),
                error: run.error,
                started_at_ts: run.started_at_ts,
                completed_at_ts: run.completed_at_ts,
            })
            .collect();
        turns.sort_by_key(|turn| std::cmp::Reverse(turn.started_at_ts));
        turns.truncate(limit.min(1_000));
        Ok(turns)
    }

    /// Chat sessions, most recently active first. The session record orders the
    /// list; title, preview, count and status come from each listed session's history.
    pub async fn list_chat_sessions(&self, limit: usize) -> anyhow::Result<Vec<ChatSessionSummary>> {
        let history = self.history()?;
        let mut records = Vec::new();
        for record in self.scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)? {
            if self.is_chat_session(&record.session_id)? {
                records.push(record);
            }
        }
        records.sort_by_key(|s| std::cmp::Reverse(s.updated_at_ts));
        records.truncate(limit);
        let mut sessions = Vec::with_capacity(records.len());
        for record in records {
            let turns = history.conversation(&record.session_id).await?;
            sessions.push(summarize_session(&record.session_id.clone(), Some(record), &turns));
        }
        Ok(sessions)
    }

    pub async fn list_recent_tool_calls(&self, limit: usize) -> anyhow::Result<Vec<ToolCallEntry>> {
        let mut calls = self.scan_state::<ToolCallEntry>(NS_TOOL_CALLS)?;
        calls.sort_by_key(|call| std::cmp::Reverse(call.started_at_ts));
        calls.truncate(limit.min(1_000));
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

    pub(crate) fn tool_receipts(
        &self,
        turn_id: &str,
        after: Option<&[u8]>,
    ) -> anyhow::Result<(Vec<ToolReceiptFact>, Option<Vec<u8>>)> {
        let prefix = scoped_prefix(turn_id);
        anyhow::ensure!(after.is_none_or(|a| a.starts_with(&prefix)), "invalid tool receipt cursor");
        let page = self.state.scan_page_after(NS_TOOL_CALLS_BY_TURN, &prefix, after, 50, 200)?;
        let mut facts = Vec::new();
        for index in page.entries {
            let id: String = serde_json::from_value(index.value)?;
            let call: ToolCallEntry = self
                .get_state(NS_TOOL_CALLS, id.as_bytes())?
                .ok_or_else(|| anyhow::anyhow!("tool receipt index has no call"))?;
            anyhow::ensure!(call.turn_id == turn_id, "tool receipt belongs to another turn");
            facts.push(ToolReceiptFact {
                role: call
                    .effect_contract
                    .work_role
                    .unwrap_or(crate::tools::types::WorkToolRole::Unknown),
                id,
                name: call.tool_name,
                outcome: call.outcome,
                terminal: call.completed_at_ts.is_some(),
            });
        }
        Ok((facts, page.next_after))
    }

    /// Caches a turn's projection. A non-chat turn is also presented in history:
    /// while it runs, as a snapshot in its open turn; once it ended, as the final
    /// view its turn closes with.
    pub async fn upsert_conversation_turn(&self, turn: &ConversationTurnRecord) -> anyhow::Result<()> {
        if turn.run_kind != RunKind::Chat {
            if let Some(context) = self.context() {
                if turn.status == ConversationStatus::Running {
                    context.record_presentation(turn).await?;
                } else {
                    let mut run = crate::runtime::run::RunContext::external(
                        &turn.session_id,
                        &turn.run_id,
                        &crate::features::FeatureSnapshot::default(),
                    )
                    .with_topic(turn.topic_id);
                    run.kind = turn.run_kind;
                    let outcome = crate::runtime::context::turn_outcome(
                        turn.status,
                        turn.error.as_deref(),
                        None,
                        turn.elapsed_ms,
                    )?;
                    context.close_turn(&run, outcome, Some(turn)).await?;
                }
            }
        }
        self.cache_conversation_turn(turn)
    }

    pub(crate) fn cache_conversation_turn(&self, turn: &ConversationTurnRecord) -> anyhow::Result<()> {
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

    pub async fn load_conversation_turns(&self, session_id: &str) -> anyhow::Result<Vec<ConversationTurnRecord>> {
        self.history()?.conversation(session_id).await
    }

    pub async fn get_conversation_turn(&self, session_id: &str, run_id: &str) -> anyhow::Result<Option<ConversationTurnRecord>> {
        let history = self.history()?;
        for _ in 0..3 {
            let reader = history.session_reader(session_id).await?;
            let turn = reader.find(run_id).await;
            if reader.current().await? {
                return turn;
            }
        }
        anyhow::bail!("conversation changed repeatedly while locating turn");
    }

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
        let now = now_u64();
        let project = ProjectRecord {
            id: format!("proj-{}", ulid::Ulid::new()),
            name: trimmed_name,
            workspace_root: normalize_project_workspace_root(workspace_root)?,
            instructions: normalize_optional_block_text(instructions),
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
        for mut session in self.scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)? {
            if session.project_id.as_deref() == Some(project_id) {
                session.project_id = None;
                session.updated_at_ts = now;
                self.put_state(NS_CHAT_SESSIONS, session.session_id.as_bytes(), &session)?;
            }
        }
        Ok(true)
    }

    pub fn get_project_sync(&self, project_id: &str) -> anyhow::Result<Option<ProjectRecord>> {
        self.get_state(NS_PROJECTS, project_id.as_bytes())
    }

    pub fn list_projects_sync(&self) -> anyhow::Result<Vec<ProjectRecord>> {
        self.scan_state(NS_PROJECTS)
    }

    pub fn session_project_sync(&self, session_id: &str) -> anyhow::Result<Option<ProjectRecord>> {
        let Some(session) = self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())? else {
            return Ok(None);
        };
        match session.project_id {
            Some(project_id) => self.get_state(NS_PROJECTS, project_id.as_bytes()),
            None => Ok(None),
        }
    }

    pub async fn get_chat_session_summary(&self, session_id: &str) -> anyhow::Result<Option<ChatSessionSummary>> {
        if !self.is_chat_session(session_id)? {
            return Ok(None);
        }
        let rec: Option<ChatSessionRecord> = self.get_state(NS_CHAT_SESSIONS, session_id.as_bytes())?;
        let turns = self.history()?.conversation(session_id).await?;
        if rec.is_none() && turns.is_empty() {
            return Ok(None);
        }
        Ok(Some(summarize_session(session_id, rec, &turns)))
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
            anyhow::ensure!(self.get_project(pid).await?.is_some(), "project '{pid}' does not exist");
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
        self.assert_chat_session(session_id)?;
        let mut session = match self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())? {
            Some(record) => record,
            None => {
                if self.get_chat_session_summary(session_id).await?.is_none() {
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
                anyhow::ensure!(self.get_project(pid).await?.is_some(), "project '{pid}' does not exist");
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
        if self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?.is_none()
            && self.get_chat_session_summary(session_id).await?.is_none()
        {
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

    pub async fn truncate_conversation_from(&self, session_id: &str, run_id: &str) -> anyhow::Result<usize> {
        self.claim_chat_session(session_id)?;
        let history = self.history()?;
        let visible: Vec<_> = history
            .conversation(session_id)
            .await?
            .into_iter()
            .filter(|t| t.disposition == ConversationDisposition::Visible)
            .collect();
        let pos = visible
            .iter()
            .position(|t| t.run_id == run_id)
            .ok_or_else(|| anyhow::anyhow!("turn '{run_id}' not found in session '{session_id}'"))?;
        for turn in &visible[pos..] {
            history
                .set_disposition(session_id, &turn.run_id, ConversationDisposition::Undone)
                .await?;
        }
        self.record_chat_activity(session_id).await?;
        Ok(visible.len() - pos)
    }

    pub async fn fork_session(
        &self,
        source_session: &str,
        up_to_run_id: Option<&str>,
        title: Option<String>,
    ) -> anyhow::Result<ChatSessionSummary> {
        let source_summary = self
            .get_chat_session_summary(source_session)
            .await?
            .ok_or_else(|| anyhow::anyhow!("unknown session '{source_session}'"))?;
        let derived_title = title
            .map(|raw| normalize_single_line_text(&raw))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("{} (Fork)", source_summary.title));
        let new_session_id = uuid::Uuid::new_v4().to_string();

        for turn in self
            .history()?
            .fork_session_history(source_session, &new_session_id, up_to_run_id)
            .await?
        {
            self.cache_conversation_turn(&turn)?;
        }

        let now = now_u64();
        self.put_state(
            NS_CHAT_SESSIONS,
            new_session_id.as_bytes(),
            &ChatSessionRecord {
                session_id: new_session_id.clone(),
                title: Some(derived_title),
                project_id: source_summary.project_id,
                source: "chat".to_owned(),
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
        self.state.replace_prefix(NS_CONVERSATION_TURNS, scoped_prefix(session_id), Vec::new())?;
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

    pub(crate) async fn clear_chat_session_data_unchecked(&self, session_id: &str) -> anyhow::Result<()> {
        self.clear_session_entries_only(session_id).await?;
        self.ensure_chat_session(session_id, "chat").await
    }

    pub(crate) fn put_state<T: Serialize>(&self, namespace: &str, key: &[u8], value: &T) -> anyhow::Result<()> {
        self.state.put(namespace, key, serde_json::to_value(value)?)?;
        Ok(())
    }

    pub(crate) fn get_state<T: DeserializeOwned>(&self, namespace: &str, key: &[u8]) -> anyhow::Result<Option<T>> {
        self.state
            .get(namespace, key)?
            .map(|e| serde_json::from_value(e.value))
            .transpose()
            .map_err(Into::into)
    }

    pub(crate) fn scan_state<T: DeserializeOwned>(&self, namespace: &str) -> anyhow::Result<Vec<T>> {
        self.scan_state_prefix(namespace, [])
    }

    pub(crate) fn scan_state_prefix<T: DeserializeOwned>(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
    ) -> anyhow::Result<Vec<T>> {
        self.state
            .scan_prefix(namespace, prefix, usize::MAX)?
            .into_iter()
            .map(|e| serde_json::from_value(e.value))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}

/// A session as listed: its record's identity and times, and from its history
/// the latest turn's status, the visible turn count, and title and preview text.
fn summarize_session(
    session_id: &str,
    rec: Option<ChatSessionRecord>,
    turns: &[ConversationTurnRecord],
) -> ChatSessionSummary {
    let explicit_title = rec
        .as_ref()
        .and_then(|r| r.title.clone())
        .filter(|t| !t.trim().is_empty());
    let (source, created_at_ts, updated_at_ts, project_id) = match rec {
        Some(r) => (r.source, r.created_at_ts, r.updated_at_ts, r.project_id),
        None => {
            let started = turns.first().map_or(0, |t| t.started_at_ts);
            let updated = turns
                .iter()
                .map(|t| t.completed_at_ts.unwrap_or(t.started_at_ts))
                .max()
                .unwrap_or(started);
            ("chat".to_string(), started, updated, None)
        }
    };
    let visible: Vec<_> = turns
        .iter()
        .filter(|t| t.disposition == ConversationDisposition::Visible)
        .collect();
    let title = explicit_title
        .or_else(|| visible.iter().find_map(|t| conversation_user_text(t)).map(|t| t.trim().to_string()))
        .unwrap_or_else(|| session_id.to_string());
    ChatSessionSummary {
        session_id: session_id.to_string(),
        title,
        preview: visible
            .iter()
            .rev()
            .find_map(|t| conversation_preview(t))
            .unwrap_or_default()
            .to_string(),
        source,
        status: turns
            .last()
            .map_or("idle", |t| conversation_status_label(t.status))
            .to_string(),
        turn_count: visible.len(),
        created_at_ts,
        updated_at_ts,
        project_id,
    }
}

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

fn conversation_entry(
    state: &StateStore,
    session_id: &str,
    run_id: &str,
) -> anyhow::Result<Option<(StateEntry, ConversationTurnRecord)>> {
    state
        .get(NS_CONVERSATION_TURNS, conversation_turn_key_from_ids(session_id, run_id))?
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

fn tool_entry(
    state: &StateStore,
    session_id: &str,
    run_id: &str,
    tool_call_id: &str,
    ctx: &str,
) -> anyhow::Result<Option<(StateEntry, ToolCallEntry)>> {
    let Some(entry) = state.get(NS_TOOL_CALLS, tool_call_id.as_bytes())? else {
        return Ok(None);
    };
    let call: ToolCallEntry = serde_json::from_value(entry.value.clone())?;
    anyhow::ensure!(
        call.session_id == session_id && call.turn_id == run_id && call.tool_call_id == tool_call_id,
        "canonical tool-call identity does not match the {ctx}"
    );
    anyhow::ensure!(call.outcome.is_some(), "running tool calls cannot back terminal memory evidence");
    Ok(Some((entry, call)))
}

fn conversation_text_bytes(content: &ConversationItemContent) -> anyhow::Result<Vec<u8>> {
    match content {
        ConversationItemContent::UserMessage { text, .. }
        | ConversationItemContent::AssistantMessage { text } => Ok(text.as_bytes().to_vec()),
        _ => anyhow::bail!("only user or assistant messages can back text evidence"),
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
            ConversationItemContent::AssistantMessage { text } if !text.trim().is_empty() =>
            {
                Some(text.as_str())
            }
            ConversationItemContent::ToolCall { summary, .. } if !summary.trim().is_empty() => {
                Some(summary.as_str())
            }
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
            let canonical = plugin_config::validate_workspace_root(&raw).map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(Some(canonical.to_string_lossy().into_owned()))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use crate::agent::types::AgentEvent;
    use crate::llm::types::ChatContentPart;
    use crate::runtime::context::{turn_outcome, ContextCoordinator};
    use crate::runtime::conversation::{
        ConversationDisposition, ConversationItemContent, ConversationItemRecord, ConversationStatus,
        ConversationTurnRecord,
    };
    use crate::runtime::run::{RunContext, RunKind};
    use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolOutcome};
    use miumiu_contracts::model::ModelMessage;

    use super::{tool_entry, RuntimeSourceKind, RuntimeStore, NS_TOOL_CALLS};

    /// A runtime store with the history it reads conversations from.
    fn open_with_history(dir: &Path) -> (Arc<RuntimeStore>, Arc<ContextCoordinator>) {
        let store = Arc::new(RuntimeStore::open(dir.join("runtime")).unwrap());
        let database = Arc::new(crate::runtime::context::open_database(dir.join("context")).unwrap());
        let context = ContextCoordinator::new(database, store.clone()).unwrap();
        (store, context)
    }

    /// Records a chat turn that asked `question`, optionally answered, and ended completed.
    async fn completed_turn(context: &Arc<ContextCoordinator>, session: &str, question: &str, answer: Option<&str>) -> String {
        let run = RunContext::chat(session, &crate::features::standard_snapshot());
        let record = ConversationTurnRecord::new(session, &run.run_id, RunKind::Chat, question);
        let turn = context.begin_turn(run.clone(), vec![ChatContentPart::text(question)], record, None).await.unwrap();
        if let Some(answer) = answer {
            turn.start_model_draft(1, format!("{}:draft", run.run_id)).await.unwrap();
            turn.stream_draft(AgentEvent::TextDelta { delta: answer.into() }).await.unwrap();
            turn.finish_model(&ModelMessage::assistant(answer)).await.unwrap();
        }
        let outcome = turn_outcome(ConversationStatus::Completed, None, None, None).unwrap();
        context.close_turn(&run, outcome, None).await.unwrap();
        run.run_id
    }

    #[tokio::test]
    async fn runtime_records_receipts_and_sources_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let contract = ToolEffectContract::idempotent_write().with_idempotency_key_support();
        let memory_exposure = MemoryExposureContract::json_pointers(
            vec!["/title".into()], vec!["/eventId".into()], vec!["/code".into()], 512,
        ).unwrap();

        let (store, context) = open_with_history(temp.path());
        store.ensure_chat_session("session-1", "chat").await.unwrap();
        let mut turn = ConversationTurnRecord::new("session-1", "turn-1", RunKind::Chat, "Remember tea");
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "assistant-1".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 40,
            completed_at_ts: Some(42),
            content: ConversationItemContent::AssistantMessage { text: "I will remember".into() },
        });
        store.upsert_conversation_turn(&turn).await.unwrap();
        store.record_tool_call_start("session-1", "turn-1", "call-1", "calendar.create", &serde_json::json!({"title": "Lunch"}), contract, memory_exposure.clone(), true).await.unwrap();
        store.record_tool_call_end("call-1", r#"{"error":"connection reset"}"#, ToolOutcome::EffectUnknown, Some("connection reset")).await.unwrap();
        store.record_tool_call_start("session-1", "turn-1", "call-running", "calendar.create", &serde_json::json!({"title": "Dinner"}), contract, MemoryExposureContract::none(), true).await.unwrap();
        store.state().put(NS_TOOL_CALLS, b"unrelated-corrupt-record", serde_json::json!({"not": "a tool call"})).unwrap();
        drop((store, context));

        let (reopened, _context) = open_with_history(temp.path());
        let sessions = reopened.list_chat_sessions(10).await.unwrap();
        assert_eq!((sessions.len(), sessions[0].session_id.as_str(), sessions[0].source.as_str()), (1, "session-1", "chat"));
        let receipt = reopened.get_tool_call("call-1").await.unwrap().unwrap();
        assert_eq!((receipt.effect_contract, receipt.memory_exposure, receipt.outcome, receipt.status.as_str()), (contract, memory_exposure, Some(ToolOutcome::EffectUnknown), "failed"));
        let receipts: Vec<_> = reopened.tool_receipts("turn-1", None).unwrap().0.into_iter().filter(|r| r.outcome.is_some()).map(|r| r.id).collect();
        assert_eq!(receipts, vec!["call-1"]);

        let assistant = RuntimeStore::conversation_source(reopened.state(), "session-1", "turn-1", "assistant-1").unwrap().unwrap();
        assert_eq!(RuntimeStore::resolve_source(reopened.state(), &assistant.session_id, &assistant.run_id, assistant.observed_state_revision, &assistant.source).unwrap(), b"I will remember");
        let (entry, call) = tool_entry(reopened.state(), "session-1", "turn-1", "call-1", "test").unwrap().unwrap();
        let tool = RuntimeSourceKind::ToolCall { tool_call_id: "call-1".into() };
        assert_eq!(RuntimeStore::resolve_source(reopened.state(), "session-1", "turn-1", entry.revision, &tool).unwrap(), serde_json::to_vec(&call).unwrap());
    }

    #[tokio::test]
    async fn project_crud_and_session_metadata_preserve_title_and_unassign_on_delete() {
        let temp = tempfile::tempdir().unwrap();
        let (store, context) = open_with_history(temp.path());
        let ws = tempfile::tempdir().unwrap();
        assert!(store.create_project("   ", None, None).await.is_err());
        assert!(store.create_project("Bad Root", Some("/".into()), None).await.is_err());

        let created = store.create_project("  Paris   Trip  ", Some(ws.path().to_string_lossy().into_owned()), Some("  Prefer trains  ".into())).await.unwrap();
        assert_eq!((created.name.as_str(), created.workspace_root.is_some(), created.instructions.as_deref()), ("Paris Trip", true, Some("Prefer trains")));
        let updated = store.update_project(&created.id, Some("France 2026".into()), None, Some(Some("Updated".into()))).await.unwrap().unwrap();
        assert_eq!((updated.name.as_str(), updated.instructions.as_deref()), ("France 2026", Some("Updated")));

        let summary = store.create_session_metadata("sess-proj-1", "chat", Some("Custom Title".into()), Some(created.id.clone())).await.unwrap();
        assert_eq!((summary.title.as_str(), summary.project_id.as_deref()), ("Custom Title", Some(created.id.as_str())));
        completed_turn(&context, "sess-proj-1", "Build a plan", None).await;
        let found = store.list_chat_sessions(10).await.unwrap().into_iter().find(|s| s.session_id == "sess-proj-1").unwrap();
        assert_eq!((found.title.as_str(), found.project_id.as_deref(), found.turn_count, found.status.as_str()), ("Custom Title", Some(created.id.as_str()), 1, "completed"));

        store.clear_chat_session_data_unchecked("sess-proj-1").await.unwrap();
        let cleared = store.get_chat_session_summary("sess-proj-1").await.unwrap().unwrap();
        assert_eq!((cleared.title.as_str(), cleared.project_id.as_deref(), cleared.turn_count, cleared.status.as_str()), ("Custom Title", Some(created.id.as_str()), 0, "idle"));

        assert!(store.delete_project(&created.id).await.unwrap() && store.list_projects().await.unwrap().is_empty());
        assert_eq!(store.get_chat_session_summary("sess-proj-1").await.unwrap().unwrap().project_id, None);
        assert!(store.delete_session("sess-proj-1").await.unwrap() && !store.delete_session("sess-proj-1").await.unwrap());
        assert!(store.get_chat_session_summary("sess-proj-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn truncate_from_and_fork_session_isolate_histories() {
        let temp = tempfile::tempdir().unwrap();
        let (store, context) = open_with_history(temp.path());
        let proj = store.create_project("Notebook", None, None).await.unwrap();
        store.create_session_metadata("sess-src", "chat", Some("Original Thread".into()), Some(proj.id.clone())).await.unwrap();
        let first = completed_turn(&context, "sess-src", "First question", Some("First answer")).await;
        let second = completed_turn(&context, "sess-src", "Second question", Some("Second answer")).await;
        let forked = store.fork_session("sess-src", Some(&first), None).await.unwrap();
        assert_eq!((forked.title.as_str(), forked.project_id.as_deref()), ("Original Thread (Fork)", Some(proj.id.as_str())));
        assert_eq!(store.load_conversation_turns(&forked.session_id).await.unwrap()[0].items.len(), 2);

        assert_eq!(store.truncate_conversation_from("sess-src", &second).await.unwrap(), 1);
        let src_visible: Vec<_> = store.load_conversation_turns("sess-src").await.unwrap().into_iter().filter(|t| t.disposition == ConversationDisposition::Visible).collect();
        assert_eq!((src_visible.len(), src_visible[0].run_id.as_str()), (1, first.as_str()));
        assert_eq!(store.load_conversation_turns(&forked.session_id).await.unwrap().len(), 1);
        assert!(!store.commit_session_undo("sess-src", &second).await.unwrap());
        assert!(store.commit_session_undo("sess-src", &first).await.unwrap());
        assert_eq!(store.get_chat_session_summary("sess-src").await.unwrap().unwrap().turn_count, 0);
    }
}
