//! Durable context coordination. mmdb owns history, checkpoints and memories; the runtime
//! holds ephemeral execution state and caches, never a second history.
mod direct_tool;
pub(crate) use direct_tool::DirectToolRecord;
#[cfg(feature = "feature-memory")]
mod distill;
#[cfg(feature = "feature-memory")]
pub(crate) use distill::{DistillRecord, DistillSource, DistilledChange, DistilledWrite};
#[cfg(all(test, feature = "feature-memory"))]
pub(crate) use distill::RECORD_TEXT_BYTES;
mod memories;
mod memory_prefix;
mod read;
pub use read::{ContextReadRequest, ContextSourcePage};
pub(crate) mod planner;
mod recovery;
mod session_end;
mod session_index;
#[cfg(test)]
mod tests;
mod tool;
#[cfg(feature = "feature-work")]
pub(crate) use tool::record_pin_schema;
mod turn;
pub use turn::ContextTurn;
mod turns;
pub(crate) use turns::{opening_kind, turn_outcome};
#[cfg(feature = "feature-work")]
pub(crate) use turns::{turn_receipts, CallReceipt};
mod user_turn;
#[cfg(test)]
pub(crate) use user_turn::HumanTurnLease;
pub(crate) use user_turn::UserTurnHandle;
mod window;
pub use window::{bounded_tool_output, WindowBudget};
pub(crate) mod working;

use crate::llm::types::{ChatContentPart, ImageSource};
use crate::runtime::conversation::{ConversationEvent, ConversationTurnRecord};
use crate::runtime::run::RunContext;
use crate::runtime::store::RuntimeStore;
use mmdb::context::*;
use mmdb::{Actor, Database, OperationId, Scope};
use mmdb::{StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{atomic::AtomicBool, Arc};
use tokio::sync::{broadcast, Mutex};

const OWNER: &str = "local-user";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct UserHistory {
    pub parts: Vec<ChatContentPart>,
    pub turn: ConversationTurnRecord,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ExecutionHistory {
    pub execution_input: crate::runtime::execution::ExecutionInput,
    pub parts: Vec<ChatContentPart>,
    pub turn: ConversationTurnRecord,
}

pub struct ContextCoordinator {
    presentations: broadcast::Sender<ConversationEvent>,
    pub(crate) database: Arc<Database>,
    pub(crate) runtime: Arc<RuntimeStore>,
    pub(crate) state: Arc<StateStore>,
    pub(crate) topics: std::sync::OnceLock<Arc<crate::runtime::topic::TopicRegistry>>,
    write: Mutex<()>,
    session_cache: std::sync::Mutex<HashMap<String, Arc<session_index::CachedSession>>>,
    shadow_planner: AtomicBool,
    dispatch_generation: OperationId,
    blocking: Arc<crate::runtime::blocking::BlockingTasks>,
}

impl ContextCoordinator {
    pub fn new(
        database: Arc<Database>,
        runtime: Arc<RuntimeStore>,
    ) -> anyhow::Result<Arc<Self>> {
        database.context(ContextAccess::new(OWNER, Actor::System))?;
        let state = runtime.shared_state();
        let era = serde_json::to_value(database.era_id())?;
        if let Some(previous) = state.get("context.era", "current")? {
            if previous.value != era {
                for namespace in [
                    "context.compact",
                    "context.dialogue_revision",
                    "runtime.session_topics_v1",
                    "runtime.work_dialogue_v2",
                ] {
                    state.replace_prefix(namespace, [], Vec::new())?;
                }
                runtime.forget_chat_sessions()?;
            }
        }
        state.put("context.era", "current", era)?;
        let coordinator = Arc::new(Self {
            presentations: broadcast::channel(1024).0,
            database,
            state: runtime.shared_state(),
            runtime,
            topics: std::sync::OnceLock::new(),
            write: Mutex::new(()),
            session_cache: Default::default(),
            shadow_planner: AtomicBool::new(false),
            dispatch_generation: OperationId::new(),
            blocking: Arc::default(),
        });
        coordinator.runtime.attach_context(&coordinator);
        Ok(coordinator)
    }

    pub(crate) fn attach_topics(&self, topics: Arc<crate::runtime::topic::TopicRegistry>) {
        let _ = self.topics.set(topics);
    }

    pub(crate) fn topics(&self) -> Option<&Arc<crate::runtime::topic::TopicRegistry>> {
        self.topics.get()
    }

    /// Collects the last `limit` visible foreground turns as pure user/assistant
    /// text excerpts (excluding tool payloads) for lightweight inbound topic routing.
    pub(crate) async fn recent_turn_excerpts(
        &self,
        session: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<crate::runtime::topic::RecentTurnExcerpt>> {
        let turns = self.conversation(session).await?;
        let mut excerpts = Vec::new();
        for turn in turns
            .into_iter()
            .filter(|t| {
                t.disposition == crate::runtime::conversation::ConversationDisposition::Visible
                    && t.run_kind == crate::runtime::run::RunKind::Chat
            })
            .rev()
            .take(limit)
        {
            let mut user = String::new();
            let mut assistant = String::new();
            for item in &turn.items {
                match &item.content {
                    crate::runtime::conversation::ConversationItemContent::UserMessage {
                        text,
                        ..
                    } if user.is_empty() => {
                        user = text.clone();
                    }
                    crate::runtime::conversation::ConversationItemContent::AssistantMessage {
                        text,
                    } if !text.is_empty() => {
                        assistant = text.clone();
                    }
                    _ => {}
                }
            }
            excerpts.push(crate::runtime::topic::RecentTurnExcerpt {
                topic_id: turn.topic_id,
                user,
                assistant,
            });
        }
        excerpts.reverse();
        Ok(excerpts)
    }

    pub(crate) fn subscribe_presentations(&self) -> broadcast::Receiver<ConversationEvent> {
        self.presentations.subscribe()
    }

    pub(crate) async fn drain_storage_jobs(&self) {
        self.blocking.drain().await;
    }

    pub(crate) fn access(&self, run: Option<&RunContext>, actor: Actor) -> ContextAccess {
        let mut access = ContextAccess::new(OWNER, actor);
        if let Some(run) = run {
            access.agent = Some(run.profile_id.clone());
            access.session = Some(run.session_id.clone());
            access.run = Some(run.run_id.clone());
            access.parent_run = run.parent_run_id.clone();
        }
        access
    }

    pub(crate) async fn call<T: Send + 'static>(
        &self,
        access: ContextAccess,
        call: impl FnOnce(&ContextStore<'_>) -> ContextResult<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let database = self.database.clone();
        self.blocking
            .run(move || call(&database.context(access)?))
            .await?
            .map_err(Into::into)
    }

    /// Appends a record to the open turn of `run`, or of its parent run.
    pub(crate) async fn append(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
    ) -> anyhow::Result<WriteReceipt> {
        self.append_marked(run, TurnMark::Continue, event_id, kind, payload, Vec::new())
            .await
    }

    /// [`Self::append`] with availability dependencies.
    pub(crate) async fn append_with_sources(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<WriteReceipt> {
        self.append_marked(run, TurnMark::Continue, event_id, kind, payload, sources)
            .await
    }

    /// [`Self::append`], unless a record was already appended under
    /// `event_id`, whatever it held: for a note whose wording may differ
    /// between tries (it quotes an error), the first one stands. Returns
    /// whether it appended.
    pub(crate) async fn append_first(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
    ) -> anyhow::Result<bool> {
        let operation = operation_id(&event_id);
        let recorded = self
            .call(self.access(Some(run), Actor::System), move |store| store.operation_receipt(operation))
            .await?;
        if recorded.is_some() {
            return Ok(false);
        }
        self.append(run, event_id, kind, payload).await?;
        Ok(true)
    }

    /// Appends a standalone notice that is a whole turn by itself.
    #[cfg(test)]
    pub(crate) async fn append_once(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
    ) -> anyhow::Result<WriteReceipt> {
        self.append_marked(run, TurnMark::once(TurnKind::Notice), event_id, kind, payload, Vec::new())
            .await
    }

    pub(crate) async fn append_marked(
        &self,
        run: &RunContext,
        turn: TurnMark,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<WriteReceipt> {
        Ok(self
            .append_timed(run, turn, event_id, kind, payload, sources)
            .await?
            .0)
    }

    async fn append_timed(
        &self,
        run: &RunContext,
        turn: TurnMark,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<(WriteReceipt, u64)> {
        let _guard = self.write.lock().await;
        let is_view_change = kind == HistoryKind::Notice
            && (payload.get("session_clear").and_then(Value::as_bool) == Some(true)
                || payload.get("disposition").is_some());
        if is_view_change {
            // Ahead of the record as well as after it: a crash between the two
            // can only invalidate a frozen intake that is still current.
            let session = run.session_id.clone();
            let position = self
                .call(self.access(None, Actor::System), move |store| store.history_position(&session))
                .await?;
            self.bump_dialogue_revision(&run.session_id, position.saturating_add(1))?;
        }
        let access = self.access(Some(run), Actor::System);
        let operation = operation_id(&event_id);
        let session = run.session_id.clone();
        let topic_id = run.topic_id.map(|id| id.to_string());
        let bytes = serde_json::to_vec(&payload)?;
        let database = self.database.clone();
        let (receipt, occurred_at_ms) = self
            .blocking
            .run(move || -> anyhow::Result<(WriteReceipt, u64)> {
                let store = database.context(access)?;
                let occurred_at_ms = store
                    .operation_receipt(operation)?
                    .map(|r| store.inspect_header(&r.pin))
                    .transpose()?
                    .map_or_else(
                        || chrono::Utc::now().timestamp_millis(),
                        |h| h.temporal.observed_at_ms,
                    );
                let input = HistoryInput {
                    sources,
                    session,
                    topic_id,
                    event_id,
                    scope: Scope::Personal,
                    kind,
                    turn,
                    media_type: "application/json".into(),
                    occurred_at_ms,
                    expected_sequence: None,
                };
                let receipt = store.append_history(operation, input, bytes.as_slice())?;
                Ok((receipt, occurred_at_ms.max(0) as u64))
            })
            .await??;
        if is_view_change {
            self.bump_dialogue_revision(&run.session_id, receipt.history_sequence.unwrap_or(0))?;
        }
        Ok((receipt, occurred_at_ms))
    }

    pub(super) fn bump_dialogue_revision(&self, session: &str, sequence: u64) -> anyhow::Result<()> {
        for _ in 0..4 {
            let prior = self.state.get("context.dialogue_revision", session)?;
            if sequence <= prior.as_ref().and_then(|e| e.value.as_u64()).unwrap_or(0) {
                return Ok(());
            }
            match self.state.apply(
                "context.dialogue_revision",
                vec![StateMutation::Put {
                    key: session.as_bytes().to_vec(),
                    value: serde_json::json!(sequence),
                    expected_revision: Some(prior.map_or(0, |e| e.revision)),
                }],
            ) {
                Ok(()) => return Ok(()),
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                Err(err) => return Err(err.into()),
            }
        }
        anyhow::bail!("dialogue revision CAS contention")
    }

    pub async fn begin_turn(
        self: &Arc<Self>,
        run: RunContext,
        parts: Vec<ChatContentPart>,
        turn: ConversationTurnRecord,
        events: Option<broadcast::Sender<ConversationEvent>>,
    ) -> anyhow::Result<Arc<ContextTurn>> {
        anyhow::ensure!(
            run.work.is_none() && run.kind != crate::runtime::run::RunKind::Work,
            "work input requires its authority"
        );
        self.runtime.claim_chat_session(&run.session_id)?;
        let parts = self.snapshot_parts(parts).await?;
        let payload = serde_json::to_value(UserHistory {
            parts: parts.clone(),
            turn: turn.clone(),
        })?;
        self.runtime.record_chat_activity(&run.session_id).await?;
        let receipt = self
            .append_marked(
                &run,
                TurnMark::Open { kind: opening_kind(&run) },
                format!("{}:user", run.run_id),
                HistoryKind::UserMessage,
                payload,
                Vec::new(),
            )
            .await?;
        self.finish_init_turn(run, receipt, turn, events, parts, None, Vec::new(), Vec::new())
            .await
    }

    /// Opens the turn of an agent call in its child session: the task, as the
    /// first record of the call's run, sourced from what the call depends on
    /// (the parent's record of the call). The turn's effects are checked
    /// against the same sources. Only a child session takes it, and only for
    /// the run of the call it was made for: a chat session's turns open with
    /// `begin_turn`, which claims the session for chat.
    pub(crate) async fn begin_child_turn(
        self: &Arc<Self>,
        run: RunContext,
        task: Vec<ChatContentPart>,
        turn: ConversationTurnRecord,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<Arc<ContextTurn>> {
        let child = self
            .runtime
            .child_of(&run.session_id)?
            .ok_or_else(|| anyhow::anyhow!("session '{}' is no child session", run.session_id))?;
        anyhow::ensure!(
            run.kind == crate::runtime::run::RunKind::Subagent
                && run.work.is_none()
                && run.parent_run_id.as_deref() == Some(child.parent_run.as_str()),
            "a child turn is the subagent run of the call its session was made for"
        );
        let parts = self.snapshot_parts(task).await?;
        let payload = serde_json::to_value(UserHistory {
            parts: parts.clone(),
            turn: turn.clone(),
        })?;
        let receipt = self
            .append_marked(
                &run,
                TurnMark::Open { kind: TurnKind::Agent },
                format!("{}:task", run.run_id),
                HistoryKind::UserMessage,
                payload,
                sources.clone(),
            )
            .await?;
        self.finish_init_turn(run, receipt, turn, None, parts, None, Vec::new(), sources)
            .await
    }

    /// A delegated prompt is a sourced execution notice in the existing work
    /// session. It cannot create a human turn or acknowledge the root input.
    pub(crate) async fn begin_work_child(
        self: &Arc<Self>,
        execution: &crate::runtime::execution::ExecutionHandle,
        prompt: &str,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<Arc<ContextTurn>> {
        use crate::runtime::conversation::{ConversationItemContent, NoticeLevel};
        let run = execution.run();
        execution.validate_run(run)?;
        anyhow::ensure!(
            run.kind == crate::runtime::run::RunKind::Subagent && run.work.is_some(),
            "child work lease required"
        );
        let mut turn = ConversationTurnRecord::new(&run.session_id, &run.run_id, run.kind, prompt);
        turn.topic_id = run.topic_id;
        turn.items[0].content = ConversationItemContent::Notice {
            level: NoticeLevel::Info,
            text: prompt.into(),
        };
        let payload = serde_json::json!({
            "delegated_task": prompt,
            "rootRun": run.parent_run_id,
            "work": run.work
        });
        let receipt = self
            .append_marked(
                run,
                TurnMark::Open { kind: opening_kind(run) },
                format!("{}:delegate-input", run.run_id),
                HistoryKind::Notice,
                payload,
                sources.clone(),
            )
            .await?;
        let goal = Some(receipt.pin.clone());
        self.finish_init_turn(
            run.clone(),
            receipt,
            turn,
            None,
            vec![ChatContentPart::text(prompt)],
            goal,
            sources.clone(),
            sources,
        )
        .await
    }

    pub(crate) async fn begin_execution(
        self: &Arc<Self>,
        input: &crate::runtime::execution::ExecutionInput,
        execution: &crate::runtime::execution::ExecutionHandle,
        mut turn: ConversationTurnRecord,
        events: Option<broadcast::Sender<ConversationEvent>>,
    ) -> anyhow::Result<Arc<ContextTurn>> {
        execution.validate_input(input)?;
        let stored_run = crate::runtime::run::RunEngine::new(self.runtime.clone())
            .get_run(&input.run.run_id)?
            .ok_or_else(|| anyhow::anyhow!("work run missing"))?;
        turn.started_at_ts = stored_run.started_at_ts;
        for item in &mut turn.items {
            item.started_at_ts = stored_run.started_at_ts;
            item.completed_at_ts = Some(stored_run.started_at_ts);
        }
        let parts = vec![ChatContentPart::text(input.model_text()?)];
        let payload = serde_json::to_value(ExecutionHistory {
            execution_input: input.clone(),
            parts: parts.clone(),
            turn: turn.clone(),
        })?;
        let receipt = self
            .append_marked(
                &input.run,
                TurnMark::Open { kind: opening_kind(&input.run) },
                format!("{}:work-input", input.run.run_id),
                HistoryKind::Notice,
                payload,
                input.guard_sources(),
            )
            .await?;
        execution.inputs_delivered(receipt.pin.clone()).await?;
        self.finish_init_turn(
            input.run.clone(),
            receipt,
            turn,
            events,
            parts,
            Some(input.authorization_source.clone()),
            input.continuation_sources.clone(),
            input.guard_sources(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_init_turn(
        self: &Arc<Self>,
        run: RunContext,
        receipt: WriteReceipt,
        mut turn: ConversationTurnRecord,
        events: Option<broadcast::Sender<ConversationEvent>>,
        parts: Vec<ChatContentPart>,
        goal: Option<RecordPin>,
        constraints: Vec<RecordPin>,
        context_sources: Vec<RecordPin>,
    ) -> anyhow::Result<Arc<ContextTurn>> {
        if let Some(first) = turn.items.first_mut() {
            first.source = Some(receipt.pin.clone());
        }
        let epoch = self.availability_epoch().await?;
        self.working_boundary(
            &run,
            miumiu_contracts::working_context::Boundary::Start {
                original: receipt.pin.clone(),
                goal,
                constraints,
            },
        )
        .await;
        let ctx_turn = ContextTurn::new(self.clone(), run, turn, receipt, events, parts, epoch);
        ctx_turn.add_context_sources(context_sources).await?;
        Ok(ctx_turn)
    }

    pub async fn request_compaction(&self, session: &str) -> anyhow::Result<bool> {
        self.request_topic_compaction(session, None).await
    }

    pub async fn request_topic_compaction(
        &self,
        session: &str,
        topic_id: Option<miumiu_core::TopicId>,
    ) -> anyhow::Result<bool> {
        let session_owned = session.to_owned();
        let position = self
            .call(self.access(None, Actor::System), move |store| {
                store.history_position(&session_owned)
            })
            .await?;
        if position == 0 {
            return Ok(false);
        }
        let key = match topic_id {
            Some(tid) => format!("{session}:{tid}"),
            None => session.to_owned(),
        };
        self.state.put("context.compact", key, serde_json::json!(true))?;
        Ok(true)
    }

    pub(crate) fn dialogue_revision(&self, session: &str) -> anyhow::Result<u64> {
        Ok(self
            .state
            .get("context.dialogue_revision", session)?
            .and_then(|e| e.value.as_u64())
            .unwrap_or(0))
    }

    pub(crate) async fn availability_epoch(&self) -> anyhow::Result<u64> {
        self.call(self.access(None, Actor::System), |store| store.availability_epoch())
            .await
    }

    async fn snapshot_parts(
        &self,
        mut parts: Vec<ChatContentPart>,
    ) -> anyhow::Result<Vec<ChatContentPart>> {
        use base64::Engine;
        for part in &mut parts {
            if let ChatContentPart::Image { source: ImageSource::LocalPath { path }, alt } = part {
                let path = path.clone();
                let (mime_type, data) = self
                    .blocking
                    .run(move || -> anyhow::Result<_> {
                        use std::io::Read;
                        let mut bytes = Vec::new();
                        std::fs::File::open(&path)?
                            .take(32 * 1024 * 1024 + 1)
                            .read_to_end(&mut bytes)?;
                        anyhow::ensure!(bytes.len() <= 32 * 1024 * 1024, "local image exceeds 32 MiB");
                        let mime = match std::path::Path::new(&path)
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(str::to_lowercase)
                            .as_deref()
                        {
                            Some("jpg" | "jpeg") => "image/jpeg",
                            Some("gif") => "image/gif",
                            Some("webp") => "image/webp",
                            _ => "image/png",
                        };
                        Ok((mime.to_owned(), base64::engine::general_purpose::STANDARD.encode(bytes)))
                    })
                    .await??;
                *part = ChatContentPart::Image {
                    source: ImageSource::Base64 { mime_type, data },
                    alt: alt.clone(),
                };
            }
        }
        Ok(parts)
    }

    pub(crate) async fn frozen_model_parts(
        &self,
        original: &[ChatContentPart],
        frozen: &[ChatContentPart],
        mut model: Vec<ChatContentPart>,
    ) -> anyhow::Result<Vec<ChatContentPart>> {
        for part in &mut model {
            if let ChatContentPart::Image { source: ImageSource::LocalPath { path }, .. } = part {
                if let Some(index) = original.iter().position(|p| {
                    matches!(p, ChatContentPart::Image { source: ImageSource::LocalPath { path: s }, .. } if s == path)
                }) {
                    *part = frozen[index].clone();
                }
            }
        }
        self.snapshot_parts(model).await
    }
}

pub(crate) fn operation_id(identity: &str) -> OperationId {
    let digest = blake3::hash(identity.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    OperationId(ulid::Ulid(u128::from_be_bytes(bytes)))
}

pub(crate) fn bounded_text(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(crate) fn open_database(path: impl AsRef<std::path::Path>) -> anyhow::Result<Database> {
    let path = path.as_ref();
    Ok(match std::fs::symlink_metadata(path) {
        Ok(_) => Database::open(path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Database::create(path)?,
        Err(e) => return Err(e.into()),
    })
}
