//! Durable context coordination. mmdb owns history and ontology; the runtime
//! holds replayable write intents and execution state, never a second history.
mod read;
pub use read::{ContextReadRequest, ContextSourcePage};
mod actions;
pub use actions::{ActionArgument, ActionBinding};
mod recovery;
mod session_index;
#[cfg(test)]
mod tests;
mod tool;
mod turn;
mod user_turn;
#[cfg(test)]
pub(crate) use user_turn::HumanTurnLease;
pub(crate) use user_turn::UserTurnHandle;
mod window;
pub use turn::ContextTurn;
pub use window::{bounded_tool_output, WindowBudget};

use crate::llm::types::ChatContentPart;
use crate::runtime::conversation::{ConversationEvent, ConversationTurnRecord};
use crate::runtime::run::RunContext;
use crate::runtime::store::RuntimeStore;
use mmdb::context::*;
use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope};
use mmdb::{StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

const NS_PENDING: &str = "context.pending_history";
const NS_ANCHORS: &str = "context.turn_anchors";
const OWNER: &str = "local-user";

#[derive(Clone, Serialize, Deserialize)]
struct HistoryIntent {
    era: mmdb::native_memory::EraId,
    access: ContextAccess,
    operation: OperationId,
    input: HistoryInput,
    payload: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct CheckpointIntent {
    era: mmdb::native_memory::EraId,
    access: ContextAccess,
    input: CheckpointInput,
    operation: OperationId,
}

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
    pub(crate) database: Arc<MemoryDatabase>,
    pub(crate) runtime: Arc<RuntimeStore>,
    pub(crate) state: Arc<StateStore>,
    write: Mutex<()>,
    session_index_write: Mutex<()>,
    blocking: Arc<crate::runtime::blocking::BlockingTasks>,
    action_registrations: std::sync::Mutex<Vec<actions::ActionRegistrations>>,
    #[cfg(test)]
    fail_ack: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_action_completion: std::sync::atomic::AtomicBool,
}

impl ContextCoordinator {
    pub fn new(
        database: Arc<MemoryDatabase>,
        runtime: Arc<RuntimeStore>,
    ) -> anyhow::Result<Arc<Self>> {
        database.context(ContextAccess::new(OWNER, Actor::System))?;
        let state = runtime.shared_state();
        let era = serde_json::to_value(database.era_id())?;
        if let Some(previous) = state.get("context.era", "current")? {
            if previous.value != era {
                // Reset invalidates replay material from the old store era.
                // External execution facts remain in the runtime ledger.
                for namespace in [
                    NS_PENDING,
                    NS_ANCHORS,
                    "context.pending_checkpoints",
                    "context.compact",
                    "context.action_bindings",
                    "context.action_completions",
                    "context.dialogue_revision",
                ] {
                    state.replace_prefix(namespace, [], Vec::new())?;
                }
                runtime.invalidate_context_projections()?;
            }
        }
        state.put("context.era", "current", era)?;
        let coordinator = Arc::new(Self {
            presentations: broadcast::channel(1024).0,
            database,
            state: runtime.shared_state(),
            runtime,
            write: Mutex::new(()),
            session_index_write: Mutex::new(()),
            blocking: Arc::default(),
            action_registrations: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            fail_ack: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_action_completion: std::sync::atomic::AtomicBool::new(false),
        });
        coordinator.runtime.attach_context(&coordinator);
        Ok(coordinator)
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
            access.session = Some(run.thread_id.clone());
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

    pub(crate) async fn append(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
    ) -> anyhow::Result<WriteReceipt> {
        self.append_with_sources(run, event_id, kind, payload, Vec::new())
            .await
    }

    pub(crate) async fn append_with_sources(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<WriteReceipt> {
        let (receipt, _) = self
            .append_timed(run, event_id, kind, payload, sources)
            .await?;
        Ok(receipt)
    }

    async fn append_timed(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<(WriteReceipt, u64)> {
        let _guard = self.write.lock().await;
        self.recover_pending_locked().await?;
        let access = self.access(Some(run), Actor::System);
        let operation = operation_id(&event_id);
        let previous = self
            .call(access.clone(), move |store| {
                store
                    .operation_receipt(operation)?
                    .map(|receipt| store.inspect_header(&receipt.pin))
                    .transpose()
            })
            .await?;
        let intent = HistoryIntent {
            era: self.database.era_id(),
            access,
            operation,
            input: HistoryInput {
                sources,
                session: run.thread_id.clone(),
                event_id,
                scope: Scope::Personal,
                kind,
                media_type: "application/json".into(),
                occurred_at_ms: previous.map_or_else(
                    || chrono::Utc::now().timestamp_millis(),
                    |header| header.temporal.observed_at_ms,
                ),
                expected_sequence: None,
            },
            payload: serde_json::to_string(&payload)?,
        };
        let state = self.state.clone();
        let stored = intent.clone();
        self.blocking
            .run(move || {
                state.put(
                    NS_PENDING,
                    stored.operation.to_string(),
                    serde_json::to_value(stored)?,
                )
            })
            .await??;
        let occurred_at_ms = intent.input.occurred_at_ms.max(0) as u64;
        Ok((self.commit_intent(intent).await?, occurred_at_ms))
    }

    async fn commit_intent(&self, intent: HistoryIntent) -> anyhow::Result<WriteReceipt> {
        anyhow::ensure!(
            intent.era == self.database.era_id(),
            "history intent belongs to a retired context era"
        );
        let operation = intent.operation;
        let session_change = if intent.input.kind == HistoryKind::Notice {
            let value: Value = serde_json::from_str(&intent.payload)?;
            (value.get("session_clear").and_then(Value::as_bool) == Some(true)
                || value.get("disposition").is_some())
            .then(|| intent.input.session.clone())
        } else {
            None
        };
        let result = self
            .call(intent.access, move |store| {
                store.append_history(operation, intent.input, intent.payload.as_bytes())
            })
            .await;
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => {
                if rejected_intent(&error) {
                    // A rejected intent was never committed and cannot be made
                    // valid by replaying it. Keep all committed originals.
                    self.state.apply(
                        NS_PENDING,
                        vec![StateMutation::Delete {
                            key: operation.to_string().into_bytes(),
                            expected_revision: None,
                        }],
                    )?;
                }
                return Err(error);
            }
        };
        #[cfg(test)]
        if self
            .fail_ack
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected history acknowledgement loss");
        }
        let state = self.state.clone();
        let sequence = receipt.history_sequence.unwrap_or(0);
        self.blocking
            .run(move || {
                let mut mutations = vec![mmdb::NamespacedStateMutation::new(
                    NS_PENDING,
                    StateMutation::Delete {
                        key: operation.to_string().into_bytes(),
                        expected_revision: None,
                    },
                )];
                if let Some(session) = session_change {
                    let prior = state.get("context.dialogue_revision", &session)?;
                    let value = prior.as_ref().and_then(|e| e.value.as_u64()).unwrap_or(0);
                    if sequence > value {
                        mutations.push(mmdb::NamespacedStateMutation::new(
                            "context.dialogue_revision",
                            StateMutation::Put {
                                key: session.into_bytes(),
                                value: serde_json::json!(sequence),
                                expected_revision: Some(prior.map_or(0, |e| e.revision)),
                            },
                        ));
                    }
                }
                state.apply_namespaced(mutations)
            })
            .await??;
        Ok(receipt)
    }

    async fn recover_pending_locked(&self) -> anyhow::Result<usize> {
        let state = self.state.clone();
        let pending = loop {
            let state = state.clone();
            let page = self
                .blocking
                .run(move || state.sparse_queue_head(NS_PENDING, 64, 256))
                .await??;
            if let Some(page) = page {
                break page.entries;
            }
            tokio::task::yield_now().await;
        };
        let count = pending.len();
        for entry in pending {
            match self.commit_intent(serde_json::from_value(entry.value)?).await {
                Ok(_) => {}
                Err(error) if rejected_intent(&error) => tracing::warn!("discarded a permanently rejected context intent; committed originals are retained"),
                Err(error) => return Err(error),
            }
        }
        anyhow::ensure!(
            count < 64,
            "context recovery batch exhausted; finish recovery before accepting more input"
        );
        Ok(count)
    }

    /// Only replays storage writes; it never invokes a model or a tool.
    pub async fn recover_pending(&self) -> anyhow::Result<usize> {
        let _guard = self.write.lock().await;
        let history = self.recover_pending_locked().await?;
        let state = self.state.clone();
        let pending = self
            .blocking
            .run(move || state.scan_prefix("context.pending_checkpoints", [], 64))
            .await??;
        anyhow::ensure!(pending.len() < 64, "checkpoint recovery batch exhausted");
        let count = pending.len();
        for entry in pending {
            let intent: CheckpointIntent = serde_json::from_value(entry.value)?;
            anyhow::ensure!(
                intent.era == self.database.era_id(),
                "checkpoint intent belongs to a retired era"
            );
            let result = self
                .call(intent.access, move |store| {
                    store.save_checkpoint(intent.operation, intent.input)
                })
                .await;
            match result {
                Ok(_) => {}
                Err(error) if rejected_intent(&error) => {
                    tracing::warn!("discarded an unadopted checkpoint after its inputs changed; original history retained");
                }
                Err(error) => return Err(error),
            }
            self.state.apply(
                "context.pending_checkpoints",
                vec![StateMutation::Delete {
                    key: entry.key,
                    expected_revision: Some(entry.revision),
                }],
            )?;
        }
        Ok(history + count)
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
        self.runtime.claim_chat_session(&run.thread_id)?;
        let epoch = self.availability_epoch().await?;
        let parts = self.snapshot_parts(parts).await?;
        let receipt = self
            .append(
                &run,
                format!("{}:user", run.run_id),
                HistoryKind::UserMessage,
                serde_json::to_value(UserHistory {
                    parts: parts.clone(),
                    turn: turn.clone(),
                })?,
            )
            .await?;
        let state = self.state.clone();
        let key = run.run_id.clone();
        let value = serde_json::to_value(&receipt)?;
        self.blocking
            .run(move || state.put(NS_ANCHORS, key, value))
            .await??;
        let mut turn = turn;
        if let Some(user) = turn.items.first_mut() {
            user.source = Some(receipt.pin.clone());
        }
        self.runtime
            .ensure_chat_session(&run.thread_id, "chat")
            .await?;
        self.runtime.cache_conversation_turn(&turn)?;
        Ok(ContextTurn::new(
            self.clone(),
            run,
            turn,
            receipt,
            events,
            parts,
            epoch,
        ))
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
        let epoch = self.availability_epoch().await?;
        let receipt=self.append_with_sources(run,format!("{}:delegate-input",run.run_id),HistoryKind::Notice,
            serde_json::json!({"delegated_task":prompt,"rootRun":run.parent_run_id,"work":run.work}),sources.clone()).await?;
        let mut turn = ConversationTurnRecord::new(&run.thread_id, &run.run_id, run.kind, prompt);
        turn.items[0].source = Some(receipt.pin.clone());
        turn.items[0].content = ConversationItemContent::Notice {
            level: NoticeLevel::Info,
            text: prompt.into(),
        };
        let turn = ContextTurn::new(
            self.clone(),
            run.clone(),
            turn,
            receipt,
            None,
            vec![ChatContentPart::text(prompt)],
            epoch,
        );
        turn.add_context_sources(sources).await?;
        Ok(turn)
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
        let epoch = self.availability_epoch().await?;
        let parts = vec![ChatContentPart::text(input.model_text()?)];
        let receipt = self
            .append_with_sources(
                &input.run,
                format!("{}:work-input", input.run.run_id),
                HistoryKind::Notice,
                serde_json::to_value(ExecutionHistory {
                    execution_input: input.clone(),
                    parts: parts.clone(),
                    turn: turn.clone(),
                })?,
                input.sources(),
            )
            .await?;
        let state = self.state.clone();
        let key = input.run.run_id.clone();
        let value = serde_json::to_value(&receipt)?;
        self.blocking
            .run(move || state.put(NS_ANCHORS, key, value))
            .await??;
        if let Some(item) = turn.items.first_mut() {
            item.source = Some(receipt.pin.clone());
        }
        self.runtime.cache_conversation_turn(&turn)?;
        execution.inputs_delivered(receipt.pin.clone()).await?;
        let context = ContextTurn::new(
            self.clone(),
            input.run.clone(),
            turn,
            receipt,
            events,
            parts,
            epoch,
        );
        context.add_context_sources(input.sources()).await?;
        Ok(context)
    }

    pub async fn recall(&self, run: &RunContext, text: String) -> anyhow::Result<ContextRecall> {
        let text = bounded_text(&text, 4096).to_owned();
        if text.trim().is_empty() {
            return Ok(ContextRecall {
                hits: Vec::new(),
                candidates_examined: 0,
                edges_examined: 0,
                truncated: false,
            });
        }
        self.call(self.access(Some(run), Actor::Assistant), move |store| {
            store.recall(ContextQuery {
                text,
                seeds: Vec::new(),
                valid_at_ms: Some(chrono::Utc::now().timestamp_millis()),
                budget: RecallBudget::default(),
            })
        })
        .await
    }

    pub async fn request_compaction(&self, session: &str) -> anyhow::Result<bool> {
        let session_owned = session.to_owned();
        let position = self
            .call(self.access(None, Actor::System), move |store| {
                store.history_position(&session_owned)
            })
            .await?;
        if position == 0 {
            return Ok(false);
        }
        self.state
            .put("context.compact", session, serde_json::json!(true))?;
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
        self.call(self.access(None, Actor::System), |store| {
            store.availability_epoch()
        })
        .await
    }

    pub async fn history(
        &self,
        session: &str,
        after: u64,
        limit: usize,
    ) -> anyhow::Result<HistoryPage> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            store.history(&session, after, limit)
        })
        .await
    }

    pub async fn read_payload(
        &self,
        pin: RecordPin,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<PayloadPage> {
        self.call(self.access(None, Actor::System), move |store| {
            store.read_payload(&pin, offset, limit)
        })
        .await
    }

    pub(crate) async fn read_json(&self, header: &RecordHeader) -> anyhow::Result<Value> {
        anyhow::ensure!(
            header.payload.bytes <= 512 * 1024,
            "original requires paged reading: {:?}",
            header.pin
        );
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let page = self
                .read_payload(header.pin.clone(), offset, MAX_PAYLOAD_PAGE_BYTES)
                .await?;
            bytes.extend(page.bytes);
            match page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        Ok(serde_json::from_slice(&bytes)?)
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

impl ContextCoordinator {
    async fn snapshot_parts(
        &self,
        mut parts: Vec<ChatContentPart>,
    ) -> anyhow::Result<Vec<ChatContentPart>> {
        use crate::llm::types::ImageSource;
        use base64::Engine;
        for part in &mut parts {
            if let ChatContentPart::Image {
                source: ImageSource::LocalPath { path },
                alt,
            } = part
            {
                let path = path.clone();
                let (mime_type, data) = self
                    .blocking
                    .run(move || -> anyhow::Result<_> {
                        use std::io::Read;
                        let file = std::fs::File::open(&path)?;
                        let mut bytes = Vec::new();
                        file.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
                        anyhow::ensure!(
                            bytes.len() <= 32 * 1024 * 1024,
                            "local image exceeds 32 MiB"
                        );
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
                        Ok((
                            mime.to_owned(),
                            base64::engine::general_purpose::STANDARD.encode(bytes),
                        ))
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
        use crate::llm::types::ImageSource;
        for part in &mut model {
            if let ChatContentPart::Image {
                source: ImageSource::LocalPath { path },
                ..
            } = part
            {
                if let Some(index) = original.iter().position(|part| matches!(part, ChatContentPart::Image { source: ImageSource::LocalPath { path: source }, .. } if source == path)) {
                    *part = frozen[index].clone();
                }
            }
        }
        self.snapshot_parts(model).await
    }
}

fn rejected_intent(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ContextError>().is_some_and(|error| {
        matches!(
            error,
            ContextError::InvalidInput(_)
                | ContextError::AccessDenied
                | ContextError::Unavailable(_)
                | ContextError::NotFound(_)
                | ContextError::RevisionConflict { .. }
                | ContextError::IdempotencyConflict
                | ContextError::HistoryConflict { .. }
                | ContextError::BudgetExceeded
        )
    })
}
