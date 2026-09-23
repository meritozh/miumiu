//! Per-session chat runtime: `SessionRuntime` / `SessionAgent` / durable turn execution.
//!
//! Owns one isolated chat session per id: its own `Agent`, a per-session lock
//! that serializes turns, the durable turn loop (prepared turn, recorder task,
//! terminal commit), LRU eviction, idle cleanup and graceful abort.
//!
//! Dependency boundary: `miumiu-contracts` + `miumiu-core` + `miumiu-storage-contracts`
//! + `plugin-store` + `plugin-context` + `plugin-runs` + `plugin-prompts` +
//! `plugin-agents` + `plugin-metrics` + `plugin-feature-memory` (optional native memory).

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinSet;

use miumiu_contracts::features::KNOWLEDGE_MEMORY;
use miumiu_contracts::llm::{content_parts_text, ChatContentPart, ChatMessage};
use miumiu_core::{FeatureScopeId, FeatureSnapshot};
use miumiu_storage_contracts::conversation::{
    ConversationEvent, ConversationItemContent, ConversationProjector, ConversationStatus,
    ConversationTurnRecord,
};
use plugin_agents::{Agent, AgentEvent, AgentFactory, AgentTurn};
use plugin_context::ContextCoordinator;
use plugin_feature_memory::system::{
    AssistantMemory, BeginTurn, PreparedTurnMemory, TerminalTurnRef,
};
use plugin_metrics::Metrics;
use plugin_prompts::{PromptRequest, PromptRuntime};
use plugin_runs::{RunContext, RunEngine, RunGuard, RunKind, RunPhase, RunRecord, RunStatus};
use plugin_store::RuntimeStore;

pub struct ActiveTurn {
    request_id: Option<String>,
    turn: AgentTurn,
}

/// One isolated chat session. Holds its own `Agent` and a per-session lock that
/// serializes `prompt` calls so two concurrent HTTP requests on the same
/// session id can't interleave history.
pub struct SessionAgent {
    pub session_id: String,
    pub agent: Arc<Agent>,
    pub store: Arc<RuntimeStore>,
    pub memory: Option<Arc<AssistantMemory>>,
    pub context: Option<Arc<ContextCoordinator>>,
    pub run_engine: Arc<RunEngine>,
    pub prompts: Arc<PromptRuntime>,
    pub metrics: Arc<Metrics>,
    pub conversation_tx: broadcast::Sender<ConversationEvent>,
    pub memory_wakeup_tx: Option<mpsc::Sender<()>>,
    pub feature_snapshot: Arc<FeatureSnapshot>,
    pub prompt_lock: Mutex<()>,
    pub active_turn: std::sync::Mutex<Option<ActiveTurn>>,
    /// Timestamp of last activity (turn start). Used for LRU eviction.
    pub last_active: std::sync::atomic::AtomicU64,
}

pub struct SessionRuntime {
    pub builder: Arc<AgentFactory>,
    pub store: Arc<RuntimeStore>,
    pub memory: Option<Arc<AssistantMemory>>,
    pub context: Option<Arc<ContextCoordinator>>,
    pub run_engine: Arc<RunEngine>,
    pub prompts: Arc<PromptRuntime>,
    pub metrics: Arc<Metrics>,
    pub memory_wakeup_tx: Option<mpsc::Sender<()>>,
    pub default_session: Arc<SessionAgent>,
    pub sessions: Mutex<HashMap<String, Arc<SessionAgent>>>,
    pub max_sessions: usize,
}

pub struct SessionRuntimeDependencies {
    pub store: Arc<RuntimeStore>,
    pub memory: Option<Arc<AssistantMemory>>,
    pub context: Option<Arc<ContextCoordinator>>,
    pub run_engine: Arc<RunEngine>,
    pub prompts: Arc<PromptRuntime>,
    pub metrics: Arc<Metrics>,
    pub memory_wakeup_tx: Option<mpsc::Sender<()>>,
}

impl SessionRuntime {
    pub fn new(
        builder: Arc<AgentFactory>,
        dependencies: SessionRuntimeDependencies,
        max_sessions: usize,
    ) -> Self {
        let SessionRuntimeDependencies {
            store,
            memory,
            context,
            run_engine,
            prompts,
            metrics,
            memory_wakeup_tx,
        } = dependencies;
        let memory_enabled = builder
            .default_features()
            .contains_feature_id(KNOWLEDGE_MEMORY);
        let memory = memory.filter(|_| memory_enabled);
        let memory_wakeup_tx = memory_wakeup_tx.filter(|_| memory_enabled);
        let default_session = Arc::new(SessionAgent {
            session_id: "default".to_string(),
            agent: Arc::new(builder.build("default")),
            store: store.clone(),
            memory: memory.clone(),
            context: context.clone(),
            run_engine: run_engine.clone(),
            prompts: prompts.clone(),
            metrics: metrics.clone(),
            conversation_tx: broadcast::channel(1_024).0,
            memory_wakeup_tx: memory_wakeup_tx.clone(),
            feature_snapshot: builder.default_features().clone(),
            prompt_lock: Mutex::new(()),
            active_turn: std::sync::Mutex::new(None),
            last_active: std::sync::atomic::AtomicU64::new(chrono::Utc::now().timestamp() as u64),
        });
        Self {
            builder,
            store,
            memory,
            context,
            run_engine,
            prompts,
            metrics,
            memory_wakeup_tx,
            default_session,
            sessions: Mutex::new(HashMap::new()),
            max_sessions,
        }
    }

    pub fn default_session(&self) -> &Arc<SessionAgent> {
        &self.default_session
    }

    pub async fn restore_default_session(&self) -> anyhow::Result<()> {
        let messages = self.store.load_chat_messages("default").await?;
        self.default_session.restore_messages(&messages).await?;
        self.store.ensure_chat_session("default", "chat").await
    }

    pub fn prompts(&self) -> &Arc<PromptRuntime> {
        &self.prompts
    }

    pub async fn try_create_session(&self, id: &str) -> anyhow::Result<Arc<SessionAgent>> {
        if id == self.default_session.session_id() {
            return Ok(self.default_session.clone());
        }
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get(id) {
            return Ok(session.clone());
        }
        let now = chrono::Utc::now().timestamp() as u64;
        if sessions.len() >= self.max_sessions {
            if let Some(evict_id) = sessions
                .values()
                .filter(|session| !session.has_active_turn() && Arc::strong_count(session) == 1)
                .min_by_key(|session| {
                    session
                        .last_active
                        .load(std::sync::atomic::Ordering::Relaxed)
                })
                .map(|session| session.session_id.clone())
            {
                sessions.remove(&evict_id);
            } else {
                anyhow::bail!(
                    "session capacity {} is fully occupied by active turns",
                    self.max_sessions
                );
            }
        }
        let session = Arc::new(SessionAgent {
            session_id: id.to_string(),
            agent: Arc::new(self.builder.build(id)),
            store: self.store.clone(),
            memory: self.memory.clone(),
            context: self.context.clone(),
            run_engine: self.run_engine.clone(),
            prompts: self.prompts.clone(),
            metrics: self.metrics.clone(),
            conversation_tx: broadcast::channel(1_024).0,
            memory_wakeup_tx: self.memory_wakeup_tx.clone(),
            feature_snapshot: self.builder.default_features().clone(),
            prompt_lock: Mutex::new(()),
            active_turn: std::sync::Mutex::new(None),
            last_active: std::sync::atomic::AtomicU64::new(now),
        });
        let messages = self.store.load_chat_messages(id).await?;
        session.restore_messages(&messages).await?;
        self.store.ensure_chat_session(id, "chat").await?;
        sessions.insert(id.to_string(), session.clone());
        Ok(session)
    }

    pub async fn create_session(&self, id: &str) -> Arc<SessionAgent> {
        loop {
            match self.try_create_session(id).await {
                Ok(session) => return session,
                Err(error) => {
                    tracing::debug!(session_id = id, "waiting for session capacity: {error}");
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
        }
    }

    pub async fn get_session(&self, id: &str) -> Option<Arc<SessionAgent>> {
        if id == self.default_session.session_id() {
            return Some(self.default_session.clone());
        }
        self.sessions.lock().await.get(id).cloned()
    }

    pub async fn drop_session(&self, id: &str) -> bool {
        let removed = self.sessions.lock().await.remove(id);
        if let Some(session) = removed {
            session.cancel_active_turn();
            true
        } else {
            false
        }
    }

    pub async fn session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    pub async fn cleanup_idle_sessions(&self, idle_timeout: std::time::Duration) -> usize {
        let now = chrono::Utc::now().timestamp() as u64;
        let timeout_secs = idle_timeout.as_secs();
        let mut sessions = self.sessions.lock().await;
        let ids = sessions
            .iter()
            .filter(|(_, session)| {
                !session.has_active_turn()
                    && Arc::strong_count(session) == 1
                    && now.saturating_sub(
                        session
                            .last_active
                            .load(std::sync::atomic::Ordering::Relaxed),
                    ) > timeout_secs
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in &ids {
            if let Some(session) = sessions.remove(id) {
                session.cancel_active_turn();
            }
        }
        ids.len()
    }

    pub async fn abort_all(&self) {
        self.default_session.cancel_active_turn();
        for session in self.sessions.lock().await.values() {
            session.cancel_active_turn();
        }
    }
}

pub struct PreparedChatTurn {
    pub context: RunContext,
    pub initial_turn: ConversationTurnRecord,
    pub agent_turn: AgentTurn,
    pub request_id: Option<String>,
    /// Exact user-authored text used for native evidence and recall.
    pub canonical_user_text: String,
    /// Exact user-authored content retained in durable conversation history.
    pub canonical_user_parts: Vec<ChatContentPart>,
}

#[derive(Default)]
struct TurnExecutionState {
    prepared_memory: Option<PreparedTurnMemory>,
    recorded_turn: Option<ConversationTurnRecord>,
    terminal_event: Option<ConversationEvent>,
    model_started: bool,
}

struct TurnExecutionInput {
    model_parts: Vec<ChatContentPart>,
    canonical_user_text: String,
    canonical_user_parts: Vec<ChatContentPart>,
    initial_turn: ConversationTurnRecord,
}

struct RecordedConversation {
    terminal_turn: ConversationTurnRecord,
    terminal_event: Option<ConversationEvent>,
}

impl PreparedChatTurn {
    pub fn run_id(&self) -> &str {
        &self.context.run_id
    }

    pub fn initial_turn(&self) -> &ConversationTurnRecord {
        &self.initial_turn
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.agent_turn.subscribe()
    }

    pub fn abort_handle(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.agent_turn.abort_handle()
    }

    pub fn bind_request_id(&mut self, request_id: String) {
        self.request_id = Some(request_id);
    }

    pub fn is_aborted(&self) -> bool {
        self.agent_turn.is_aborted()
    }
}

impl SessionAgent {
    /// The unique identifier for this session.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn feature_snapshot(&self) -> &FeatureSnapshot {
        &self.feature_snapshot
    }

    pub fn feature_scope(&self) -> FeatureScopeId {
        self.agent.feature_scope()
    }

    pub async fn restore_messages(&self, messages: &[ChatMessage]) -> anyhow::Result<()> {
        if let Some(context) = &self.context {
            self.agent
                .restore_model_window(context.restore_window(&self.session_id).await?)
                .await;
            Ok(())
        } else {
            self.agent.restore_history(messages).await
        }
    }

    pub fn subscribe_conversation(&self) -> broadcast::Receiver<ConversationEvent> {
        self.conversation_tx.subscribe()
    }

    pub fn prepare_turn(&self, display_text: impl Into<String>) -> PreparedChatTurn {
        let display_text = display_text.into();
        let context = RunContext::chat(&self.session_id, &self.feature_snapshot);
        let initial_turn = ConversationTurnRecord::new(
            &self.session_id,
            &context.run_id,
            RunKind::Chat,
            &display_text,
        );
        PreparedChatTurn {
            context,
            initial_turn,
            agent_turn: self.agent.new_turn(),
            request_id: None,
            canonical_user_parts: vec![ChatContentPart::text(&display_text)],
            canonical_user_text: display_text,
        }
    }

    pub fn prepare_turn_parts(&self, parts: Vec<ChatContentPart>) -> PreparedChatTurn {
        let mut prepared = self.prepare_turn(content_parts_text(&parts));
        prepared.canonical_user_parts = parts;
        prepared
    }

    pub fn cancel_active_turn(&self) -> bool {
        let active = self
            .active_turn
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(active) = active.as_ref() {
            active.turn.abort();
            true
        } else {
            false
        }
    }

    pub fn has_active_turn(&self) -> bool {
        self.active_turn
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    pub fn cancel_active_turn_request(&self, request_id: &str) -> bool {
        let active = self
            .active_turn
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(active) = active
            .as_ref()
            .filter(|active| active.request_id.as_deref() == Some(request_id))
        {
            active.turn.abort();
            true
        } else {
            false
        }
    }

    pub fn try_reserve_turn(&self, prepared: &PreparedChatTurn) -> bool {
        let Ok(_history_guard) = self.prompt_lock.try_lock() else {
            return false;
        };
        let mut active = self
            .active_turn
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if active.is_some() {
            return false;
        }
        *active = Some(ActiveTurn {
            request_id: prepared.request_id.clone(),
            turn: prepared.agent_turn.clone(),
        });
        true
    }

    pub fn try_lock_history(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let guard = self.prompt_lock.try_lock().ok()?;
        if self.has_active_turn() {
            return None;
        }
        Some(guard)
    }

    pub async fn lock_operation(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.prompt_lock.lock().await
    }

    pub async fn run_turn(&self, input: &str) -> anyhow::Result<()> {
        self.run_turn_parts(vec![ChatContentPart::text(input)])
            .await
    }

    pub async fn run_turn_parts(&self, parts: Vec<ChatContentPart>) -> anyhow::Result<()> {
        let prepared = self.prepare_turn_parts(parts.clone());
        self.run_prepared_turn(prepared, parts).await
    }

    /// Run a prepared turn. `parts` is provider-facing and may include file
    /// expansion, skill text, or routing instructions; canonical user content
    /// remains sealed in `prepared`.
    pub async fn run_prepared_turn(
        &self,
        prepared: PreparedChatTurn,
        parts: Vec<ChatContentPart>,
    ) -> anyhow::Result<()> {
        let _guard = self.prompt_lock.lock().await;
        let _active_turn = ActiveTurnGuard::install_with_request(
            &self.active_turn,
            &prepared.agent_turn,
            prepared.request_id.clone(),
        );
        // Mark this session as recently active for LRU eviction.
        self.last_active.store(
            chrono::Utc::now().timestamp() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );

        let PreparedChatTurn {
            context,
            mut initial_turn,
            agent_turn,
            request_id: _,
            canonical_user_text,
            canonical_user_parts,
        } = prepared;
        let turn_id = context.run_id.clone();
        self.metrics.turn_started();
        let _turn_guard = TurnGuard::new(&self.metrics, &turn_id, &self.session_id);
        tracing::info!(turn_id = %turn_id, session_id = %self.session_id, "starting turn");

        let start_event = ConversationEvent::TurnStarted {
            session_id: self.session_id.clone(),
            run_id: turn_id.clone(),
            turn: initial_turn.clone(),
        };
        let _ = self.conversation_tx.send(start_event);
        self.store.upsert_conversation_turn(&initial_turn).await?;

        let mut run = match self.run_engine.begin(context).await {
            Ok(run) => run,
            Err(error) => {
                initial_turn.status = ConversationStatus::Failed;
                initial_turn.completed_at_ts = Some(now_u64());
                initial_turn.error = Some(error.to_string());
                let _ = self.store.upsert_conversation_turn(&initial_turn).await;
                let _ = self.conversation_tx.send(ConversationEvent::TurnCompleted {
                    session_id: self.session_id.clone(),
                    run_id: turn_id.clone(),
                    status: ConversationStatus::Failed,
                    completed_at_ts: initial_turn.completed_at_ts.unwrap_or_else(now_u64),
                    error: initial_turn.error.clone(),
                    usage: None,
                });
                return Err(error);
            }
        };
        let mut execution_state = TurnExecutionState::default();
        let execution = self
            .execute_turn(
                &mut run,
                TurnExecutionInput {
                    model_parts: parts,
                    canonical_user_text,
                    canonical_user_parts,
                    initial_turn,
                },
                &agent_turn,
                &mut execution_state,
            )
            .await;
        let execution_error = execution.err();
        let finalization = match execution_error.as_ref() {
            None => run.complete().await,
            Some(error) => run.fail(&error.to_string()).await,
        };

        let durable_run = self
            .run_engine
            .get_run(&turn_id)?
            .ok_or_else(|| anyhow::anyhow!("terminal run '{turn_id}' is not durable"))?;
        let terminal_event = self
            .commit_terminal_turn(&durable_run, &mut execution_state)
            .await?;
        let _ = self.conversation_tx.send(terminal_event);

        match (execution_error, finalization.err()) {
            (None, None) => Ok(()),
            (Some(error), None) => Err(error),
            (None, Some(error)) => Err(error),
            (Some(error), Some(finalize_error)) => Err(anyhow::anyhow!(
                "{error}; additionally failed to finalize run: {finalize_error}"
            )),
        }
    }

    async fn execute_durable_turn(
        &self,
        coordinator: &Arc<ContextCoordinator>,
        run: &mut RunGuard,
        input: TurnExecutionInput,
        agent_turn: &AgentTurn,
        execution: &mut TurnExecutionState,
    ) -> anyhow::Result<()> {
        run.begin_step(RunPhase::Prepare)?;
        ensure_turn_not_aborted(agent_turn)?;
        let (history, epoch) = coordinator
            .restore_window_at_epoch(&self.session_id)
            .await?;
        self.agent.restore_model_window(history).await;
        let context = coordinator
            .begin_turn(
                run.context().clone(),
                input.canonical_user_parts.clone(),
                input.initial_turn,
                Some(self.conversation_tx.clone()),
            )
            .await?;
        context
            .window_epoch
            .store(epoch, std::sync::atomic::Ordering::SeqCst);
        let mut prefixes = Vec::new();
        if self.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY) {
            let (prefix, sources) = coordinator
                .recall_prefix_with_sources(
                    &context.run,
                    input.canonical_user_text,
                    Some(context.user.pin.clone()),
                )
                .await?;
            context.add_context_sources(sources).await?;
            prefixes.push(ChatContentPart::text(prefix));
        }
        let prompt = self.prompts.render(
            self.feature_scope(),
            &self.feature_snapshot,
            &PromptRequest {
                session_id: self.session_id.clone(),
            },
        );
        for contribution in prompt.ephemeral.into_iter().rev() {
            prefixes.insert(0, ChatContentPart::text(contribution));
        }
        ensure_turn_not_aborted(agent_turn)?;
        run.complete_step()?;
        let model_context = run.begin_step(RunPhase::AgentLoop)?;
        execution.model_started = true;
        let model_parts = coordinator
            .frozen_model_parts(
                &input.canonical_user_parts,
                &context.user_parts,
                input.model_parts,
            )
            .await?;
        let result = self
            .agent
            .prompt_parts_durable_with_turn(
                agent_turn,
                context.user_parts.clone(),
                model_parts,
                prefixes,
                model_context,
                context.clone(),
            )
            .await;
        let (turn, terminal) = context.projected_turn().await;
        execution.recorded_turn = Some(turn);
        execution.terminal_event = terminal;
        match &result {
            Ok(()) => run.complete_step()?,
            Err(error) => run.fail_step(&error.to_string())?,
        }
        run.begin_step(RunPhase::Commit)?;
        // This is a disposable working view; mmdb remains the original authority.
        self.store
            .persist_session_messages(
                &self.session_id,
                &context.run.run_id,
                &self.agent.messages().await,
            )
            .await?;
        run.complete_step()?;
        result?;
        self.metrics.inc_turns();
        Ok(())
    }

    async fn execute_turn(
        &self,
        run: &mut RunGuard,
        input: TurnExecutionInput,
        agent_turn: &AgentTurn,
        execution_state: &mut TurnExecutionState,
    ) -> anyhow::Result<()> {
        if let Some(coordinator) = &self.context {
            return self
                .execute_durable_turn(coordinator, run, input, agent_turn, execution_state)
                .await;
        }
        let TurnExecutionInput {
            model_parts,
            canonical_user_text,
            canonical_user_parts,
            initial_turn,
        } = input;
        let run_id = run.context().run_id.clone();
        run.begin_step(RunPhase::Prepare)?;
        ensure_turn_not_aborted(agent_turn)?;

        let mut ephemeral_prefix_parts = Vec::new();

        if let Some(memory) = &self.memory {
            let prepared_memory = memory
                .begin_turn(BeginTurn::new(
                    &self.session_id,
                    &run_id,
                    canonical_user_text,
                ))
                .await?;
            if !prepared_memory.context.prompt_prefix.is_empty() {
                ephemeral_prefix_parts.push(ChatContentPart::text(
                    prepared_memory.context.prompt_prefix.clone(),
                ));
            }
            execution_state.prepared_memory = Some(prepared_memory);
        }
        ensure_turn_not_aborted(agent_turn)?;

        let prompt = self.prompts.render(
            self.feature_scope(),
            &self.feature_snapshot,
            &PromptRequest {
                session_id: self.session_id.clone(),
            },
        );
        for contribution in prompt.ephemeral.into_iter().rev() {
            ephemeral_prefix_parts.insert(0, ChatContentPart::text(contribution));
        }

        run.complete_step()?;

        let model_context = run.begin_step(RunPhase::AgentLoop)?;
        ensure_turn_not_aborted(agent_turn)?;
        let mut recorder_rx = agent_turn.subscribe();
        let store = self.store.clone();
        let progress_runs = self.run_engine.clone();
        let session_id = self.session_id.clone();
        let recorder_run_id = run_id.clone();
        let conversation_tx = self.conversation_tx.clone();
        let mut recorder = tokio::spawn(async move {
            let mut projector = ConversationProjector::new(initial_turn);
            let mut terminal_event = None;
            let mut last_flush = std::time::Instant::now();
            let mut pending_delta_bytes = 0_usize;
            loop {
                let agent_event = match recorder_rx.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            run_id = %recorder_run_id,
                            skipped,
                            "conversation recorder lagged behind agent events"
                        );
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let terminal = matches!(
                    agent_event,
                    AgentEvent::Done { .. } | AgentEvent::Error { .. }
                );
                let conversation_events = projector.apply_agent_event(agent_event.clone());
                let boundary = conversation_events
                    .iter()
                    .any(ConversationEvent::is_boundary);
                for event in &conversation_events {
                    if let ConversationEvent::ItemDelta { delta, .. } = event {
                        pending_delta_bytes = pending_delta_bytes.saturating_add(delta.len());
                    }
                    if matches!(event, ConversationEvent::TurnCompleted { .. }) {
                        terminal_event = Some(event.clone());
                        continue;
                    }
                    let _ = conversation_tx.send(event.clone());
                }

                match &agent_event {
                    AgentEvent::ToolStart {
                        tool_name,
                        tool_call_id,
                        arguments,
                        effect_contract,
                        memory_exposure,
                    } => {
                        store
                            .record_tool_call_start_with_memory_exposure(
                                &session_id,
                                &recorder_run_id,
                                tool_call_id,
                                tool_name,
                                arguments,
                                *effect_contract,
                                memory_exposure.clone(),
                            )
                            .await?;
                    }
                    AgentEvent::ToolEnd {
                        tool_call_id,
                        result,
                        outcome,
                        error,
                        ..
                    } => {
                        store
                            .record_tool_call_end(tool_call_id, result, *outcome, error.as_deref())
                            .await?;
                    }
                    AgentEvent::Progress {
                        epoch,
                        model_iterations,
                        compacted_messages,
                        usage,
                    } => {
                        progress_runs.record_agent_progress(
                            &recorder_run_id,
                            *epoch,
                            *model_iterations,
                            *compacted_messages,
                            usage,
                        )?;
                    }
                    AgentEvent::TextDelta { .. }
                    | AgentEvent::Reasoning { .. }
                    | AgentEvent::TurnStart { .. }
                    | AgentEvent::Done { .. }
                    | AgentEvent::Error { .. } => {}
                }

                if terminal {
                    let terminal_turn = projector.turn().clone();
                    let mut running_turn = terminal_turn.clone();
                    running_turn.status = ConversationStatus::Running;
                    running_turn.completed_at_ts = None;
                    running_turn.error = None;
                    store.upsert_conversation_turn(&running_turn).await?;
                    return anyhow::Ok(RecordedConversation {
                        terminal_turn,
                        terminal_event,
                    });
                }

                if boundary
                    || pending_delta_bytes >= 4 * 1024
                    || last_flush.elapsed() >= std::time::Duration::from_millis(250)
                {
                    store.upsert_conversation_turn(projector.turn()).await?;
                    pending_delta_bytes = 0;
                    last_flush = std::time::Instant::now();
                }
            }
            store.upsert_conversation_turn(projector.turn()).await?;
            anyhow::Ok(RecordedConversation {
                terminal_turn: projector.turn().clone(),
                terminal_event,
            })
        });

        // This is the provider-invocation boundary. Native memory does not yet
        // expose an exposure ledger, so selected citations are not counted
        // earlier during preparation.
        execution_state.model_started = true;
        let prompt_result = self
            .agent
            .prompt_parts_with_separate_model_input_for_turn(
                canonical_user_parts,
                model_parts,
                ephemeral_prefix_parts,
                model_context,
                agent_turn,
            )
            .await;

        match tokio::time::timeout(std::time::Duration::from_secs(5), &mut recorder).await {
            Ok(join_result) => {
                let recorded = join_result??;
                execution_state.recorded_turn = Some(recorded.terminal_turn);
                execution_state.terminal_event = recorded.terminal_event;
            }
            Err(_) => {
                recorder.abort();
                let _ = recorder.await;
                tracing::warn!(run_id, "tool event recorder timed out and was stopped");
            }
        }

        match &prompt_result {
            Ok(()) => run.complete_step()?,
            Err(error) => run.fail_step(&error.to_string())?,
        }

        run.begin_step(RunPhase::Commit)?;
        let messages = self.agent.messages().await;
        self.store
            .persist_session_messages(&self.session_id, &run_id, &messages)
            .await?;
        run.complete_step()?;

        prompt_result?;
        self.metrics.inc_turns();
        Ok(())
    }

    async fn commit_terminal_turn(
        &self,
        durable_run: &RunRecord,
        execution_state: &mut TurnExecutionState,
    ) -> anyhow::Result<ConversationEvent> {
        let status = match durable_run.status {
            RunStatus::Completed => ConversationStatus::Completed,
            RunStatus::Failed => ConversationStatus::Failed,
            RunStatus::Cancelled => ConversationStatus::Cancelled,
            RunStatus::Running | RunStatus::Interrupted => {
                anyhow::bail!(
                    "run '{}' has no durable terminal decision",
                    durable_run.run_id
                )
            }
        };
        let mut turn = match execution_state.recorded_turn.take() {
            Some(turn) => turn,
            None => self
                .store
                .cached_conversation_turn(&self.session_id, &durable_run.run_id)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("conversation run '{}' is not durable", durable_run.run_id)
                })?,
        };
        let projected_terminal = execution_state.terminal_event.take();
        let (projected_completed_at, usage) = match projected_terminal {
            Some(ConversationEvent::TurnCompleted {
                completed_at_ts,
                usage,
                ..
            }) => (Some(completed_at_ts), usage),
            _ => (None, None),
        };
        let completed_at_ts = projected_completed_at
            .or(durable_run.completed_at_ts)
            .unwrap_or_else(now_u64);
        let terminal_error = match status {
            ConversationStatus::Completed => None,
            ConversationStatus::Failed | ConversationStatus::Cancelled => durable_run
                .error
                .clone()
                .or_else(|| Some("turn terminated".to_string())),
            ConversationStatus::Running | ConversationStatus::Interrupted => unreachable!(),
        };
        finalize_conversation_projection(
            &mut turn,
            status,
            completed_at_ts,
            terminal_error.clone(),
        );

        if let Some(prepared_memory) = execution_state.prepared_memory.take() {
            let memory = self.memory.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "turn '{}' prepared memory without an active memory service",
                    durable_run.run_id
                )
            })?;
            let state_commit = self.store.terminal_conversation_commit(&turn)?;
            let tool_outcome_ids = self
                .store
                .terminal_tool_outcome_ids(&durable_run.run_id)
                .await?;
            let mut terminal = match status {
                ConversationStatus::Completed => {
                    let assistant_message_id = turn.items.iter().rev().find_map(|item| {
                        matches!(
                            item.content,
                            ConversationItemContent::AssistantMessage { .. }
                        )
                        .then(|| item.item_id.clone())
                    });
                    TerminalTurnRef::completed(
                        &durable_run.run_id,
                        state_commit,
                        assistant_message_id,
                    )
                }
                ConversationStatus::Failed => TerminalTurnRef::failed(
                    &durable_run.run_id,
                    state_commit,
                    execution_state.model_started,
                ),
                ConversationStatus::Cancelled => TerminalTurnRef::cancelled(
                    &durable_run.run_id,
                    state_commit,
                    execution_state.model_started,
                ),
                ConversationStatus::Running | ConversationStatus::Interrupted => unreachable!(),
            };
            for tool_outcome_id in tool_outcome_ids {
                terminal = terminal.with_tool_outcome_id(tool_outcome_id);
            }
            memory.end_turn(prepared_memory.token, terminal).await?;
        } else {
            // A failure after the durable begin intent may leave an
            // `AwaitingBegin` job without an in-process capability. Persist the
            // canonical terminal source; `AssistantMemory::drain` will replay
            // native capture and close the turn idempotently.
            self.store.upsert_conversation_turn(&turn).await?;
            if let Some(memory) = &self.memory {
                memory.drain(std::time::Duration::ZERO).await?;
            }
        }

        // The terminal commit is the latency boundary. A bounded, coalescing
        // wakeup lets Dream/Lawyer run after this method returns without
        // blocking TurnCompleted on provider latency.
        if let Some(wakeup) = &self.memory_wakeup_tx {
            let _ = wakeup.try_send(());
        }

        Ok(ConversationEvent::TurnCompleted {
            session_id: self.session_id.clone(),
            run_id: durable_run.run_id.clone(),
            status,
            completed_at_ts,
            error: terminal_error,
            usage,
        })
    }
}

fn finalize_conversation_projection(
    turn: &mut ConversationTurnRecord,
    status: ConversationStatus,
    completed_at_ts: u64,
    error: Option<String>,
) {
    turn.status = status;
    turn.completed_at_ts = Some(completed_at_ts);
    turn.error = error;
    for item in &mut turn.items {
        let should_finalize = item.status == ConversationStatus::Running
            || (status == ConversationStatus::Cancelled
                && matches!(
                    item.status,
                    ConversationStatus::Failed | ConversationStatus::Interrupted
                ));
        if !should_finalize {
            continue;
        }
        item.status = status;
        item.completed_at_ts = Some(completed_at_ts);
        item.revision = item.revision.saturating_add(1);
    }
}

pub fn reap_finished_tasks(tasks: &mut JoinSet<()>, label: &str) {
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result {
            tracing::warn!("{label} task panicked: {error}");
        }
    }
}
fn ensure_turn_not_aborted(turn: &AgentTurn) -> anyhow::Result<()> {
    if turn.is_aborted() {
        anyhow::bail!("aborted by caller");
    }
    Ok(())
}

pub struct ActiveTurnGuard<'a> {
    slot: &'a std::sync::Mutex<Option<ActiveTurn>>,
    abort_handle: Arc<std::sync::atomic::AtomicBool>,
}

impl<'a> ActiveTurnGuard<'a> {
    pub fn install(
        slot: &'a std::sync::Mutex<Option<ActiveTurn>>,
        turn: &AgentTurn,
    ) -> ActiveTurnGuard<'a> {
        Self::install_with_request(slot, turn, None)
    }

    fn install_with_request(
        slot: &'a std::sync::Mutex<Option<ActiveTurn>>,
        turn: &AgentTurn,
        request_id: Option<String>,
    ) -> ActiveTurnGuard<'a> {
        let mut active = slot.lock().unwrap_or_else(|error| error.into_inner());
        *active = Some(ActiveTurn {
            request_id,
            turn: turn.clone(),
        });
        Self {
            slot,
            abort_handle: turn.abort_handle(),
        }
    }
}

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.slot.lock().unwrap_or_else(|error| error.into_inner());
        if active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(&active.turn.abort_handle(), &self.abort_handle))
        {
            *active = None;
        }
    }
}

/// RAII guard that decrements the active-turn counter on drop. Ensures the
/// counter is always decremented even if a turn exits via `?` or panic.
struct TurnGuard<'a> {
    metrics: &'a Metrics,
    turn_id: &'a str,
    session_id: &'a str,
}

impl<'a> TurnGuard<'a> {
    fn new(metrics: &'a Metrics, turn_id: &'a str, session_id: &'a str) -> Self {
        Self {
            metrics,
            turn_id,
            session_id,
        }
    }
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.metrics.turn_finished();
        tracing::info!(
            turn_id = %self.turn_id,
            session_id = %self.session_id,
            "turn finished"
        );
    }
}

pub async fn drain_tasks(
    tasks: &tokio::sync::Mutex<JoinSet<()>>,
    timeout: std::time::Duration,
    label: &str,
) {
    let mut task_guard = tasks.lock().await;
    if task_guard.is_empty() {
        return;
    }

    tracing::info!("waiting for {} {label} task(s) to drain", task_guard.len());
    let mut tasks = std::mem::take(&mut *task_guard);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut completed = 0usize;
    while !tasks.is_empty() {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(result)) => {
                if let Err(error) = result {
                    tracing::warn!("{label} task panicked: {error}");
                }
                completed += 1;
            }
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    "{label} tasks did not complete within {:?} ({} done, {} remaining); aborting",
                    timeout,
                    completed,
                    tasks.len()
                );
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
                break;
            }
        }
    }
    tracing::info!("drained {completed} {label} task(s)");
}
fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

// ---- nucleus Plugin wiring -------------------------------------------------

use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin, ServiceKey};
use plugin_config::AppConfig;
use plugin_feature_memory::MemoryRuntimeServices;

/// Service key under which the [`SessionRuntime`] handle is registered.
pub const SESSIONS: ServiceKey<SessionRuntime> = ServiceKey::new("miumiu/sessions");

fn session_apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Nucleus plugin that builds the [`SessionRuntime`] and installs it under
/// [`SESSIONS`]. Consumed service names match the root composition layer.
pub struct SessionRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for SessionRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.sessions"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                "miumiu/config".to_string(),
                "miumiu/runtime-store".to_string(),
                "miumiu/context".to_string(),
                "miumiu/runs".to_string(),
                "miumiu/prompts".to_string(),
                "miumiu/metrics".to_string(),
                "miumiu/agents".to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service::<AppConfig>("miumiu/config")?;
        let store = ctx.service::<RuntimeStore>("miumiu/runtime-store")?;
        let memory = ctx.try_service::<MemoryRuntimeServices>("miumiu/memory");
        let runs = ctx.service::<RunEngine>("miumiu/runs")?;
        let prompts = ctx.service::<PromptRuntime>("miumiu/prompts")?;
        let metrics = ctx.service::<Metrics>("miumiu/metrics")?;
        let agents = ctx.service::<AgentFactory>("miumiu/agents")?;
        let sessions = Arc::new(SessionRuntime::new(
            agents,
            SessionRuntimeDependencies {
                store,
                context: Some(ctx.service::<ContextCoordinator>("miumiu/context")?),
                memory: memory.as_ref().map(|services| services.memory.clone()),
                run_engine: runs,
                prompts,
                metrics,
                memory_wakeup_tx: memory.as_ref().map(|services| services.wakeup_tx.clone()),
            },
            config.daemon.max_sessions,
        ));
        sessions
            .restore_default_session()
            .await
            .map_err(|error| session_apply_error(self.name(), error))?;
        let dispose_sessions = sessions.clone();
        ctx.effect_fn(move || async move {
            dispose_sessions.abort_all().await;
        });
        ctx.provide_key(SESSIONS, sessions).await
    }
}
