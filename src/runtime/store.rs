use std::path::Path;
use std::sync::Arc;

use mmdb::context::SessionState;
use mmdb::{NamespacedStateMutation, StateMutation, StateStore, StoreFormatDescriptor};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::conversation::{
    ConversationDisposition, ConversationItemContent, ConversationStatus, ConversationTurnRecord,
};
use crate::runtime::run::{RunKind, RunRecord};

pub(crate) const RUNTIME_STORE_FORMAT_ID: &str = "miumiu-runtime-v6";

pub fn runtime_store_format() -> StoreFormatDescriptor {
    StoreFormatDescriptor::new(RUNTIME_STORE_FORMAT_ID)
        .expect("the MiuMiu runtime store format identifier is static and valid")
}

pub(crate) fn open_state_store(path: impl AsRef<Path>) -> anyhow::Result<StateStore> {
    Ok(StateStore::open_path(path, 0, &runtime_store_format())?)
}

const NS_CHAT_SESSIONS: &str = "runtime.chat_sessions";
const NS_WORK_SESSIONS: &str = "runtime.work_sessions";
const NS_RUNS: &str = "runtime.runs";
const NS_PROJECTS: &str = "runtime.projects";

pub use miumiu_contracts::log::ChatTurnEntry;
pub use miumiu_contracts::session::{ChatSessionSummary, ProjectRecord};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatSessionRecord {
    session_id: String,
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    source: String,
    created_at_ts: u64,
    updated_at_ts: u64,
    /// The session this one was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forked_from: Option<String>,
    /// What the list showed of the session when its history expired: the
    /// title, preview and counts came from that history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frozen: Option<FrozenSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrozenSummary {
    title: String,
    preview: String,
    status: String,
    turn_count: usize,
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
    /// The session of one agent call: a child session.
    Child(ChildOf),
}

/// The agent call a child session runs: the call `call_key` of the run
/// `parent_run`, which runs in `parent_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChildOf {
    pub parent_session: String,
    pub parent_run: String,
    pub call_key: String,
}

/// The child sessions of each session, keyed `{parent}/{child}`.
const NS_CHILD_SESSIONS: &str = "runtime.child_sessions_v1";

/// How deep a chain of child sessions goes at most; a child call cannot
/// delegate, so a chain is one deep today.
const MAX_CHILD_DEPTH: usize = 16;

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

    /// Forgets the chat sessions of a context era that was reset: their history is gone.
    pub(crate) fn forget_chat_sessions(&self) -> anyhow::Result<()> {
        self.state.replace_prefix(NS_CHAT_SESSIONS, [], Vec::new())?;
        Ok(())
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

    /// The session the owner answers `session_id`'s requests in: the top of
    /// its chain of child sessions, the session itself when it is no child.
    /// A link that cannot be read ends the chain there, so the request is
    /// still shown, in the session it was read up to.
    pub(crate) fn root_session(&self, session_id: &str) -> String {
        let mut session = session_id.to_owned();
        for _ in 0..MAX_CHILD_DEPTH {
            match self.child_of(&session) {
                Ok(Some(child)) => session = child.parent_session,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%session, %error, "the parent of a child session could not be read");
                    break;
                }
            }
        }
        session
    }

    /// The agent call `session_id` runs, when it is a child session.
    pub(crate) fn child_of(&self, session_id: &str) -> anyhow::Result<Option<ChildOf>> {
        Ok(self
            .state
            .get(NS_WORK_SESSIONS, session_id)?
            .map(|e| serde_json::from_value::<Option<SessionOwner>>(e.value))
            .transpose()?
            .flatten()
            .and_then(|owner| match owner {
                SessionOwner::Internal(InternalSessionPurpose::Child(child)) => Some(child),
                SessionOwner::Work(_) | SessionOwner::Internal(_) => None,
            }))
    }

    /// The child session of the call `call_key` of `parent_run`, which runs in
    /// `parent_session`: its owner row and its entry under the parent, written
    /// together. Its ids follow from the call (`ChildCall::of`), so the same
    /// call finds the same session; one that already has another owner is
    /// refused.
    pub(crate) fn child_session(
        &self,
        parent_session: &str,
        parent_run: &str,
        call_key: &str,
    ) -> anyhow::Result<miumiu_contracts::harness::ChildCall> {
        let child = miumiu_contracts::harness::ChildCall::of(parent_run, call_key);
        let owner = serde_json::to_value(InternalSessionPurpose::Child(ChildOf {
            parent_session: parent_session.into(),
            parent_run: parent_run.into(),
            call_key: call_key.into(),
        }))?;
        let owned = |entry: Option<mmdb::StateEntry>| -> anyhow::Result<bool> {
            match entry {
                Some(entry) if entry.value == owner => Ok(true),
                Some(_) => anyhow::bail!("session {} already has another owner", child.session),
                None => Ok(false),
            }
        };
        if owned(self.state.get(NS_WORK_SESSIONS, &child.session)?)? {
            return Ok(child);
        }
        let put = |namespace: &str, key: String, value: Value| {
            NamespacedStateMutation::new(
                namespace,
                StateMutation::Put { key: key.into_bytes(), value, expected_revision: Some(0) },
            )
        };
        let writes = vec![
            put(NS_WORK_SESSIONS, child.session.clone(), owner.clone()),
            put(NS_CHILD_SESSIONS, format!("{parent_session}/{}", child.session), Value::String(parent_session.into())),
        ];
        match self.state.apply_namespaced(writes) {
            Ok(()) => self.state.confirm_durable()?,
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => {
                anyhow::ensure!(owned(self.state.get(NS_WORK_SESSIONS, &child.session)?)?, "session ownership changed");
            }
            Err(error) => return Err(error.into()),
        }
        Ok(child)
    }

    /// The child sessions under `session` at any depth (up to
    /// [`MAX_CHILD_DEPTH`] levels), the deepest first: the order they end in,
    /// before `session` itself.
    pub(crate) fn child_sessions_under(&self, session: &str) -> anyhow::Result<Vec<String>> {
        let mut levels = vec![vec![session.to_owned()]];
        for _ in 0..MAX_CHILD_DEPTH {
            let mut next = Vec::new();
            for parent in levels.last().into_iter().flatten() {
                next.extend(self.child_sessions(parent)?);
            }
            if next.is_empty() {
                break;
            }
            levels.push(next);
        }
        Ok(levels.into_iter().skip(1).rev().flatten().collect())
    }

    /// The sessions registered directly under `parent`. A key is
    /// `{parent}/{child}` and session ids may hold `/`, so a row counts only
    /// when its value names `parent` too.
    fn child_sessions(&self, parent: &str) -> anyhow::Result<Vec<String>> {
        let prefix = format!("{parent}/");
        self.state
            .scan_prefix(NS_CHILD_SESSIONS, prefix.as_bytes(), usize::MAX)?
            .into_iter()
            .filter(|entry| entry.value.as_str() == Some(parent))
            .map(|entry| Ok(String::from_utf8(entry.key[prefix.len()..].to_vec())?))
            .collect()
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
            forked_from: None,
            frozen: None,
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

    /// The chat sessions with a session record, each with when its record
    /// last saw activity (ms), in no particular order.
    #[cfg(feature = "feature-memory")]
    pub(crate) fn chat_session_activity(&self) -> anyhow::Result<Vec<(String, u64)>> {
        let mut sessions = Vec::new();
        for record in self.scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)? {
            if self.is_chat_session(&record.session_id)? {
                sessions.push((record.session_id, record.updated_at_ts));
            }
        }
        Ok(sessions)
    }

    /// Keeps what the session list shows of a chat session before its
    /// history expires; `updated_at_ts`, which orders the list, stays.
    #[cfg(feature = "feature-memory")]
    pub(crate) async fn freeze_chat_session(&self, session_id: &str) -> anyhow::Result<()> {
        let Some(mut record) = self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())? else {
            return Ok(());
        };
        let turns = self.history()?.conversation(session_id).await?;
        let shown = summarize_session(session_id, Some(record.clone()), &turns);
        record.frozen = Some(FrozenSummary {
            title: shown.title,
            preview: shown.preview,
            status: shown.status,
            turn_count: shown.turn_count,
        });
        self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &record)
    }

    /// Chat sessions, most recently active first. The session record orders the
    /// list; title, preview, count and status come from each listed session's
    /// history, or for an expired session from what was frozen before it expired.
    pub async fn list_chat_sessions(&self, limit: usize) -> anyhow::Result<Vec<ChatSessionSummary>> {
        let history = self.history()?;
        let mut records = Vec::new();
        for record in self.scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)? {
            if !self.is_chat_session(&record.session_id)? {
                continue;
            }
            match history.session_state(&record.session_id).await? {
                SessionState::Purged { .. } => {}
                state => records.push((record, state)),
            }
        }
        records.sort_by_key(|(s, _)| std::cmp::Reverse(s.updated_at_ts));
        records.truncate(limit);
        let mut sessions = Vec::with_capacity(records.len());
        for (record, state) in records {
            sessions.push(self.summary_in(&history, record.session_id.clone(), Some(record), state).await?);
        }
        Ok(sessions)
    }

    /// A session as listed in `state`, which is not `Purged`.
    async fn summary_in(
        &self,
        history: &crate::runtime::context::ContextCoordinator,
        session_id: String,
        rec: Option<ChatSessionRecord>,
        state: SessionState,
    ) -> anyhow::Result<ChatSessionSummary> {
        if let SessionState::Expired { at_ms } = state {
            return Ok(expired_summary(&session_id, rec, at_ms));
        }
        let turns = history.conversation(&session_id).await?;
        Ok(summarize_session(&session_id, rec, &turns))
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
            id: format!("proj-{}", ulid::Ulid::generate()),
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

    /// A chat session as listed; `None` for one unknown or purged.
    pub async fn get_chat_session_summary(&self, session_id: &str) -> anyhow::Result<Option<ChatSessionSummary>> {
        if !self.is_chat_session(session_id)? {
            return Ok(None);
        }
        let history = self.history()?;
        let state = history.session_state(session_id).await?;
        let rec: Option<ChatSessionRecord> = self.get_state(NS_CHAT_SESSIONS, session_id.as_bytes())?;
        match state {
            SessionState::Purged { .. } => Ok(None),
            SessionState::Expired { .. } if rec.is_none() => Ok(None),
            SessionState::Expired { .. } => Ok(Some(self.summary_in(&history, session_id.to_owned(), rec, state).await?)),
            SessionState::Active => {
                let turns = history.conversation(session_id).await?;
                if rec.is_none() && turns.is_empty() {
                    return Ok(None);
                }
                Ok(Some(summarize_session(session_id, rec, &turns)))
            }
        }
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

    /// Drops a purged chat session's record (its title among it). The session
    /// keeps its ownership row, so nothing else can claim the id.
    pub(crate) fn forget_chat_session(&self, session_id: &str) -> anyhow::Result<()> {
        if self.state.get(NS_CHAT_SESSIONS, session_id)?.is_some() {
            self.state.apply(
                NS_CHAT_SESSIONS,
                vec![StateMutation::Delete { key: session_id.as_bytes().to_vec(), expected_revision: None }],
            )?;
        }
        Ok(())
    }

    /// The chat sessions forked from `session_id`, with their titles.
    pub(crate) fn forks_of(&self, session_id: &str) -> anyhow::Result<Vec<(String, Option<String>)>> {
        Ok(self
            .scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)?
            .into_iter()
            .filter(|record| record.forked_from.as_deref() == Some(session_id))
            .map(|record| (record.session_id, record.title))
            .collect())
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

        self.history()?
            .fork_session_history(source_session, &new_session_id, up_to_run_id)
            .await?;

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
                forked_from: Some(source_session.to_owned()),
                frozen: None,
            },
        )?;
        self.get_chat_session_summary(&new_session_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("forked session missing from store"))
    }

    /// Hides the session's history from its view; the originals stay in history.
    pub(crate) async fn clear_chat_session_data(&self, session_id: &str) -> anyhow::Result<()> {
        self.claim_chat_session(session_id)?;
        self.history()?.clear_session_view(session_id).await?;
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

/// An expired session as listed: what was frozen before its history expired,
/// under the title it has been renamed to since, if any.
fn expired_summary(session_id: &str, rec: Option<ChatSessionRecord>, at_ms: i64) -> ChatSessionSummary {
    let rec = rec.unwrap_or_else(|| ChatSessionRecord {
        session_id: session_id.to_owned(),
        title: None,
        project_id: None,
        source: "chat".into(),
        created_at_ts: 0,
        updated_at_ts: 0,
        forked_from: None,
        frozen: None,
    });
    let frozen = rec.frozen.clone().unwrap_or_else(|| FrozenSummary {
        title: session_id.to_owned(),
        preview: String::new(),
        status: "idle".into(),
        turn_count: 0,
    });
    ChatSessionSummary {
        session_id: session_id.to_owned(),
        title: rec.title.filter(|t| !t.trim().is_empty()).unwrap_or(frozen.title),
        preview: frozen.preview,
        source: rec.source,
        status: frozen.status,
        turn_count: frozen.turn_count,
        created_at_ts: rec.created_at_ts,
        updated_at_ts: rec.updated_at_ts,
        project_id: rec.project_id,
        expired_at_ts: Some(at_ms.max(0) as u64),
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
        expired_at_ts: None,
    }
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
    use crate::runtime::conversation::{ConversationDisposition, ConversationStatus, ConversationTurnRecord};
    use crate::runtime::run::{RunContext, RunKind};
    use miumiu_contracts::model::ModelMessage;

    use super::RuntimeStore;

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

        store.clear_chat_session_data("sess-proj-1").await.unwrap();
        let cleared = store.get_chat_session_summary("sess-proj-1").await.unwrap().unwrap();
        assert_eq!((cleared.title.as_str(), cleared.project_id.as_deref(), cleared.turn_count, cleared.status.as_str()), ("Custom Title", Some(created.id.as_str()), 0, "idle"));

        assert!(store.delete_project(&created.id).await.unwrap() && store.list_projects().await.unwrap().is_empty());
        assert_eq!(store.get_chat_session_summary("sess-proj-1").await.unwrap().unwrap().project_id, None);
    }

    /// The child sessions under a session come at any depth, the deepest
    /// first; a session whose id extends another's with `/` keeps its own.
    #[test]
    fn the_child_sessions_under_a_session_come_deepest_first() {
        let temp = tempfile::tempdir().unwrap();
        let store = RuntimeStore::open(temp.path().join("runtime")).unwrap();
        let child = store.child_session("a", "run-a", "call-1").unwrap();
        let grandchild = store.child_session(&child.session, "run-child", "call-1").unwrap();
        let beside = store.child_session("a/b", "run-ab", "call-1").unwrap();
        assert_eq!(store.child_sessions_under("a").unwrap(), [grandchild.session.clone(), child.session]);
        assert_eq!(store.child_sessions_under("a/b").unwrap(), [beside.session]);
        assert!(store.child_sessions_under(&grandchild.session).unwrap().is_empty());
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
        assert_eq!(context.conversation(&forked.session_id).await.unwrap()[0].items.len(), 2);

        assert_eq!(store.truncate_conversation_from("sess-src", &second).await.unwrap(), 1);
        let src_visible: Vec<_> = context.conversation("sess-src").await.unwrap().into_iter().filter(|t| t.disposition == ConversationDisposition::Visible).collect();
        assert_eq!((src_visible.len(), src_visible[0].run_id.as_str()), (1, first.as_str()));
        assert_eq!(context.conversation(&forked.session_id).await.unwrap().len(), 1);
        assert!(!store.commit_session_undo("sess-src", &second).await.unwrap());
        assert!(store.commit_session_undo("sess-src", &first).await.unwrap());
        assert_eq!(store.get_chat_session_summary("sess-src").await.unwrap().unwrap().turn_count, 0);
    }
}
