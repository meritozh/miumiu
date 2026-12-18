use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinSet;

use crate::agent::core::{Agent, AgentTurn};
use crate::agent::factory::AgentFactory;
use crate::agent::types::AgentEvent;
use crate::features::{FeatureScopeId, FeatureSnapshot, KNOWLEDGE_MEMORY};
use crate::llm::registry::Registry as LlmRegistry;
use crate::llm::types::{content_parts_text, ChatContentPart};
use crate::mcp::bridge::McpToolBridge;
use crate::mcp::client::{McpClientManager, McpServerConfig};
use crate::memory::paths::RuntimePaths;
use crate::runtime::context::ContextCoordinator;
use crate::runtime::conversation::{
    AttachmentRef, ConversationEvent, ConversationItemContent, ConversationStatus,
    ConversationTurnRecord,
};
use crate::runtime::graph::{GraphEngine, GraphRun, GraphRunStatus};
use crate::runtime::metrics::Metrics;
use crate::runtime::run::{RunContext, RunEngine, RunGuard, RunKind, RunPhase, RunRecord, RunStatus};
use crate::runtime::store::RuntimeStore;
use crate::skills::SkillPackage;
use crate::tools::registry::ToolRegistry;
use crate::agent::prompt::{PromptRequest, PromptRuntime};

struct ActiveTurn {
    request_id: Option<String>,
    turn: AgentTurn,
}

/// One isolated chat session with serialized prompt execution.
pub struct SessionAgent {
    harness: Arc<crate::harness::AttemptCoordinator>,
    execution: Option<Arc<crate::runtime::execution::ExecutionScope>>,
    session_id: String,
    pub agent: Arc<Agent>,
    store: Arc<RuntimeStore>,
    context: Arc<ContextCoordinator>,
    topics: Arc<crate::runtime::topic::TopicRegistry>,
    topic_router: Arc<crate::runtime::topic::TopicRouter>,
    run_engine: Arc<RunEngine>,
    prompts: Arc<PromptRuntime>,
    metrics: Arc<Metrics>,
    conversation_tx: broadcast::Sender<ConversationEvent>,
    feature_snapshot: Arc<FeatureSnapshot>,
    prompt_lock: Mutex<()>,
    inbox_change: tokio::sync::watch::Sender<u64>,
    active_turn: std::sync::Mutex<Option<ActiveTurn>>,
    #[cfg(feature = "feature-work")]
    work_intake: Arc<std::sync::OnceLock<Arc<crate::work::intake::WorkIntake>>>,
    last_active: std::sync::atomic::AtomicU64,
}

/// Where the id of the daemon's default chat session is kept.
const NS_DEFAULT_SESSION: &str = "runtime.default_session_v1";
const CURRENT_DEFAULT_SESSION: &str = "current";

pub struct SessionRuntime {
    harness: Arc<crate::harness::AttemptCoordinator>,
    builder: Arc<AgentFactory>,
    store: Arc<RuntimeStore>,
    context: Arc<ContextCoordinator>,
    topics: Arc<crate::runtime::topic::TopicRegistry>,
    topic_router: Arc<crate::runtime::topic::TopicRouter>,
    run_engine: Arc<RunEngine>,
    prompts: Arc<PromptRuntime>,
    metrics: Arc<Metrics>,
    #[cfg(feature = "feature-work")]
    work_intake: Arc<std::sync::OnceLock<Arc<crate::work::intake::WorkIntake>>>,
    sessions: crate::runtime::session_pool::SessionPool,
    /// Held while the default session is chosen, so one fresh id replaces an ended one.
    default_choice: Mutex<()>,
}

pub(crate) struct SessionRuntimeDependencies {
    pub harness: Arc<crate::harness::AttemptCoordinator>,
    pub store: Arc<RuntimeStore>,
    pub context: Arc<ContextCoordinator>,
    pub topics: Arc<crate::runtime::topic::TopicRegistry>,
    pub topic_router: Arc<crate::runtime::topic::TopicRouter>,
    pub run_engine: Arc<RunEngine>,
    pub prompts: Arc<PromptRuntime>,
    pub metrics: Arc<Metrics>,
}

impl SessionRuntime {
    pub(crate) fn new(
        builder: Arc<AgentFactory>,
        dependencies: SessionRuntimeDependencies,
        max_sessions: usize,
    ) -> Self {
        let SessionRuntimeDependencies {
            harness,
            store,
            context,
            topics,
            topic_router,
            run_engine,
            prompts,
            metrics,
        } = dependencies;
        Self {
            harness,
            builder,
            store,
            context,
            topics,
            topic_router,
            run_engine,
            prompts,
            metrics,
            #[cfg(feature = "feature-work")]
            work_intake: Arc::new(std::sync::OnceLock::new()),
            sessions: crate::runtime::session_pool::SessionPool::new(max_sessions),
            default_choice: Mutex::new(()),
        }
    }

    #[cfg(feature = "feature-work")]
    pub(crate) fn attach_work_intake(&self, intake: Arc<crate::work::intake::WorkIntake>) {
        let _ = self.work_intake.set(intake);
    }

    /// The coordinator its sessions' turns run through, for tests that control
    /// an attempt the way the daemon's harness API does.
    #[cfg(all(test, feature = "feature-work"))]
    pub(crate) fn harness(&self) -> &Arc<crate::harness::AttemptCoordinator> {
        &self.harness
    }

    /// The feature profile chat sessions run with.
    pub fn default_features(&self) -> &Arc<FeatureSnapshot> {
        self.builder.default_features()
    }

    /// The daemon's default chat session: the one `miumiu chat` and a
    /// client's first view use. Its id is kept in StateStore. Once that
    /// session has expired or been purged it is never handed out again: a
    /// fresh `chat-<ulid>` session takes its place and is kept instead.
    pub async fn default_session(&self) -> anyhow::Result<Arc<SessionAgent>> {
        let id = self.default_session_id().await?;
        self.try_create_session(&id).await
    }

    async fn default_session_id(&self) -> anyhow::Result<String> {
        let _choosing = self.default_choice.lock().await;
        let state = self.store.state();
        if let Some(entry) = state.get(NS_DEFAULT_SESSION, CURRENT_DEFAULT_SESSION)? {
            let id: String = serde_json::from_value(entry.value)?;
            if self.context.session_state(&id).await? == mmdb::context::SessionState::Active {
                return Ok(id);
            }
        }
        let id = format!("chat-{}", ulid::Ulid::new());
        self.store.ensure_chat_session(&id, "chat").await?;
        state.put(NS_DEFAULT_SESSION, CURRENT_DEFAULT_SESSION, serde_json::Value::String(id.clone()))?;
        state.confirm_durable()?;
        Ok(id)
    }

    pub(crate) fn prompts(&self) -> &Arc<PromptRuntime> {
        &self.prompts
    }

    pub async fn try_create_session(&self, id: &str) -> anyhow::Result<Arc<SessionAgent>> {
        self.store.assert_chat_session(id)?;
        self.sessions
            .open(id, || async {
                let session = Arc::new(build_session_agent(
                    &self.harness,
                    None,
                    id,
                    Arc::new(self.builder.build(id)),
                    &self.store,
                    &self.context,
                    &self.topics,
                    &self.topic_router,
                    &self.run_engine,
                    &self.prompts,
                    &self.metrics,
                    #[cfg(feature = "feature-work")]
                    self.work_intake.clone(),
                    self.builder.default_features().clone(),
                ));
                session.restore_messages().await?;
                self.store.ensure_chat_session(id, "chat").await?;
                Ok(session)
            })
            .await
    }

    pub(crate) async fn drain_execution_storage(&self) {
        self.context.drain_storage_jobs().await;
    }

    #[cfg(feature = "feature-work")]
    pub(crate) fn context(&self) -> &Arc<ContextCoordinator> {
        &self.context
    }

    #[cfg(feature = "feature-work")]
pub(crate) async fn run_work(
        &self,
        start: crate::work::execution::WorkExecutionStart,
    ) -> anyhow::Result<RunRecord> {
        let crate::work::execution::WorkExecutionStart {
            review,
            run,
            input,
            scope,
            started_at,
        } = start;
        let session_id = input.run.session_id.clone();
        let run_id = input.run.run_id.clone();
        let session = build_session_agent(
            &self.harness,
            Some(scope.clone()),
            &session_id,
            Arc::new(self.builder.build_for_execution(&session_id, &scope)),
            &self.store,
            &self.context,
            &self.topics,
            &self.topic_router,
            &self.run_engine,
            &self.prompts,
            &self.metrics,
            #[cfg(feature = "feature-work")]
            self.work_intake.clone(),
            scope.handle().features().clone(),
        );
        let initial_turn = ConversationTurnRecord::for_execution(&input)?;
        let parts = vec![ChatContentPart::text(input.model_text()?)];
        let turn = session.agent.new_turn();
        let result = session
            .execute_and_finalize(
                run,
                TurnExecutionInput {
                    selection: review.selection.clone(),
                    human_input: None,
                    model_parts: parts.clone(),
                    canonical_user_parts: parts,
                    initial_turn,
                    route_decision: None,
                    round: Some(RoundTurn { input, owner: Box::new(review) }),
                },
                &turn,
            )
            .await;
        let accounted = scope
            .handle()
            .finish_active(started_at.elapsed().as_millis().min(u64::MAX as u128) as u64)
            .await;
        scope.revoke();
        accounted?;
        result?;
        self.run_engine
            .get_run(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("work run disappeared after termination"))
    }

    pub async fn get_session(&self, id: &str) -> Option<Arc<SessionAgent>> {
        self.sessions.get(id).await
    }

    /// Opens an existing chat session: the loaded one, or one with stored history or
    /// metadata, which is loaded into the pool. An unknown id is `None`; only
    /// `try_create_session` creates sessions.
    pub async fn open_session(&self, id: &str) -> anyhow::Result<Option<Arc<SessionAgent>>> {
        if let Some(session) = self.get_session(id).await {
            return Ok(Some(session));
        }
        if self.store.get_chat_session_summary(id).await?.is_none() {
            return Ok(None);
        }
        self.try_create_session(id).await.map(Some)
    }

    pub async fn drop_session(&self, id: &str) -> bool {
        self.sessions.remove(id).await
    }

    pub async fn session_count(&self) -> usize {
        self.sessions.len().await
    }

    pub async fn cleanup_idle_sessions(&self, idle_timeout: std::time::Duration) -> usize {
        self.sessions
            .cleanup_idle(chrono::Utc::now().timestamp() as u64, idle_timeout)
            .await
    }

    pub async fn abort_all(&self) {
        self.sessions.cancel_all().await;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_session_agent(
    harness: &Arc<crate::harness::AttemptCoordinator>,
    execution: Option<Arc<crate::runtime::execution::ExecutionScope>>,
    session_id: &str,
    agent: Arc<Agent>,
    store: &Arc<RuntimeStore>,
    context: &Arc<ContextCoordinator>,
    topics: &Arc<crate::runtime::topic::TopicRegistry>,
    topic_router: &Arc<crate::runtime::topic::TopicRouter>,
    run_engine: &Arc<RunEngine>,
    prompts: &Arc<PromptRuntime>,
    metrics: &Arc<Metrics>,
    #[cfg(feature = "feature-work")]
    work_intake: Arc<std::sync::OnceLock<Arc<crate::work::intake::WorkIntake>>>,
    feature_snapshot: Arc<FeatureSnapshot>,
) -> SessionAgent {
    SessionAgent {
        harness: harness.clone(),
        execution,
        session_id: session_id.to_string(),
        agent,
        store: store.clone(),
        context: context.clone(),
        topics: topics.clone(),
        topic_router: topic_router.clone(),
        run_engine: run_engine.clone(),
        prompts: prompts.clone(),
        metrics: metrics.clone(),
        conversation_tx: broadcast::channel(1_024).0,
        feature_snapshot,
        prompt_lock: Mutex::new(()),
        inbox_change: tokio::sync::watch::channel(0).0,
        active_turn: std::sync::Mutex::new(None),
        #[cfg(feature = "feature-work")]
        work_intake,
        last_active: std::sync::atomic::AtomicU64::new(chrono::Utc::now().timestamp() as u64),
    }
}

pub struct PreparedChatTurn {
    selection: crate::harness::HarnessSelection,
    human_input: Option<crate::runtime::chat_requests::HumanInputReceipt>,
    context: RunContext,
    initial_turn: ConversationTurnRecord,
    agent_turn: AgentTurn,
    request_id: Option<String>,
    canonical_user_parts: Vec<ChatContentPart>,
    route_decision: Option<miumiu_contracts::topic::TopicRouteDecision>,
}

struct TurnExecutionState {
    /// The turn's view to close with: the turn as first presented until the
    /// harness hands back its projection.
    recorded_turn: Option<ConversationTurnRecord>,
    terminal_event: Option<ConversationEvent>,
}

struct TurnExecutionInput {
    selection: crate::harness::HarnessSelection,
    human_input: Option<crate::runtime::chat_requests::HumanInputReceipt>,
    /// The Work round this turn runs; none for a chat turn.
    round: Option<RoundTurn>,
    model_parts: Vec<ChatContentPart>,
    canonical_user_parts: Vec<ChatContentPart>,
    initial_turn: ConversationTurnRecord,
    route_decision: Option<miumiu_contracts::topic::TopicRouteDecision>,
}

/// A Work round's turn: the round's admitted input and the owner the harness
/// asks about the round's attempts.
struct RoundTurn {
    input: crate::runtime::execution::ExecutionInput,
    owner: Box<dyn crate::harness::round::RoundOwner>,
}

impl PreparedChatTurn {
    pub fn bind_harness(&mut self, selection: crate::harness::HarnessSelection) {
        self.selection = selection;
    }

    pub(crate) fn bind_human_input(&mut self, receipt: crate::runtime::chat_requests::HumanInputReceipt) {
        self.human_input = Some(receipt);
    }

    pub(crate) fn run_context(&self) -> &RunContext {
        &self.context
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.agent_turn.subscribe()
    }

    pub(crate) fn bind_request_id(&mut self, request_id: String) {
        self.request_id = Some(request_id);
    }

    pub(crate) fn bind_topic(
        &mut self,
        decision: miumiu_contracts::topic::TopicRouteDecision,
        reply_to_item_id: Option<String>,
    ) {
        self.context.topic_id = Some(decision.focus_topic_id);
        self.initial_turn.topic_id = Some(decision.focus_topic_id);
        self.initial_turn.reply_to_item_id = reply_to_item_id;
        self.route_decision = Some(decision);
    }

    #[cfg(test)]
    pub(crate) fn bind_topic_id(
        &mut self,
        topic_id: Option<miumiu_core::TopicId>,
        reply_to_item_id: Option<String>,
    ) {
        self.context.topic_id = topic_id;
        self.initial_turn.topic_id = topic_id;
        self.initial_turn.reply_to_item_id = reply_to_item_id;
    }

    #[cfg(test)]
    pub(crate) fn is_aborted(&self) -> bool {
        self.agent_turn.is_aborted()
    }
}

impl SessionAgent {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn feature_snapshot(&self) -> &FeatureSnapshot {
        &self.feature_snapshot
    }

    pub fn feature_scope(&self) -> FeatureScopeId {
        self.agent.feature_scope()
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.has_active_turn() || self.inbox_change.receiver_count() > 0
    }

    pub(crate) fn last_active_seconds(&self) -> u64 {
        self.last_active.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) async fn route_inbound_topic(
        &self,
        user_text: &str,
        explicit_topic_id: Option<miumiu_core::TopicId>,
        reply_to_item_id: Option<String>,
    ) -> anyhow::Result<miumiu_contracts::topic::TopicRouteDecision> {
        let projects = self
            .store
            .list_projects_sync()?
            .into_iter()
            .map(|p| p.id)
            .collect();
        let recent_turns = self
            .context
            .recent_turn_excerpts(&self.session_id, crate::runtime::topic::MAX_RECENT_TURNS)
            .await
            .unwrap_or_default();
        self.topic_router
            .route(crate::runtime::topic::TopicRouteRequest {
                session_id: self.session_id.clone(),
                user_text: user_text.to_string(),
                explicit_topic_id,
                reply_to_item_id,
                projects,
                recent_turns,
            })
            .await
    }

    /// Resolves the effective workspace override for a turn via the cascade:
    /// `TopicRecord -> Session Project -> Daemon Default (None)`.
    pub(crate) fn resolve_effective_workspace(
        &self,
        topic_id: Option<miumiu_core::TopicId>,
    ) -> anyhow::Result<Option<PathBuf>> {
        crate::runtime::topic::resolve_effective_workspace_and_project(
            &self.topics,
            &self.store,
            &self.session_id,
            topic_id,
        )
        .map(|(workspace, _)| workspace)
    }

    /// Freezes a per-call tool snapshot bound to the effective workspace for
    /// this session/topic without mutating shared `ToolRegistry` state.
    pub(crate) fn frozen_tool_snapshot(
        &self,
        topic_id: Option<miumiu_core::TopicId>,
    ) -> anyhow::Result<crate::tools::registry::ToolSetSnapshot> {
        if let Some(workspace) = self.resolve_effective_workspace(topic_id)? {
            return self.agent.workspace_tools_snapshot(&workspace, None);
        }
        Ok(self
            .agent
            .registry()
            .snapshot(self.feature_scope(), &self.feature_snapshot))
    }

    pub async fn restore_messages(&self) -> anyhow::Result<()> {
        self.agent
            .restore_model_window(self.context.restore_window(&self.session_id).await?)
            .await;
        Ok(())
    }

    pub fn subscribe_conversation(&self) -> broadcast::Receiver<ConversationEvent> {
        self.conversation_tx.subscribe()
    }

    pub fn prepare_turn_with_attachments(
        &self,
        display_text: impl Into<String>,
        canonical_parts: Vec<ChatContentPart>,
        attachments: Vec<AttachmentRef>,
    ) -> PreparedChatTurn {
        self.build_prepared(
            RunContext::chat(&self.session_id, &self.feature_snapshot),
            display_text.into(),
            canonical_parts,
            attachments,
        )
    }

    /// Rebuilds the turn a queued input would start; tests drive queued inputs with it.
    #[cfg(test)]
    pub(crate) fn restore_queued(&self, input: &crate::harness::inbox::InputEnvelope) -> PreparedChatTurn {
        let attachments = input
            .canonical
            .iter()
            .filter_map(|part| match part {
                ChatContentPart::Image {
                    source: crate::llm::types::ImageSource::LocalPath { path },
                    alt,
                } => {
                    let file_path = std::path::Path::new(path);
                    let (mime_type, _) = crate::runtime::conversation::mime_type_for_path(file_path);
                    let name = alt
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| file_path.file_name().and_then(|n| n.to_str()).map(str::to_owned))
                        .unwrap_or_else(|| path.clone());
                    Some(AttachmentRef {
                        path: path.clone(),
                        name,
                        mime_type,
                        size_bytes: std::fs::metadata(file_path).ok().map(|m| m.len()),
                        is_image: true,
                    })
                }
                _ => None,
            })
            .collect();
        let mut prepared = self.build_prepared(
            input.admission.run.clone(),
            content_parts_text(&input.canonical),
            input.canonical.clone(),
            attachments,
        );
        prepared.bind_request_id(input.receipt.request_id.clone());
        prepared.bind_harness(input.selection.clone());
        prepared.bind_topic_id(
            input.topic_id.or(input.admission.run.topic_id),
            input.reply_to_item_id.clone(),
        );
        prepared
    }

    fn build_prepared(
        &self,
        context: RunContext,
        display_text: String,
        canonical_parts: Vec<ChatContentPart>,
        attachments: Vec<AttachmentRef>,
    ) -> PreparedChatTurn {
        let mut initial_turn =
            ConversationTurnRecord::new(&self.session_id, &context.run_id, RunKind::Chat, &display_text);
        initial_turn.topic_id = context.topic_id;
        if !attachments.is_empty() {
            if let Some(ConversationItemContent::UserMessage { attachments: slot, .. }) =
                initial_turn.items.first_mut().map(|item| &mut item.content)
            {
                *slot = attachments;
            }
        }
        PreparedChatTurn {
            selection: Default::default(),
            human_input: None,
            context,
            initial_turn,
            agent_turn: self.agent.new_turn(),
            request_id: None,
            canonical_user_parts: canonical_parts,
            route_decision: None,
        }
    }

    pub fn cancel_active_turn(&self) -> bool {
        let active = self.active_turn.lock().unwrap_or_else(|e| e.into_inner());
        active.as_ref().is_some_and(|a| {
            a.turn.abort();
            true
        })
    }

    pub fn has_active_turn(&self) -> bool {
        self.active_turn.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    pub(crate) fn has_request(&self, request_id: &str) -> bool {
        self.active_turn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|a| a.request_id.as_deref() == Some(request_id))
    }

    pub(crate) fn cancel_input_request(&self, request_id: &str) -> anyhow::Result<&'static str> {
        let active = self.active_turn.lock().unwrap_or_else(|e| e.into_inner());
        if crate::harness::inbox::withdraw(self.store.state(), &self.session_id, request_id)? {
            self.wake_input_waiters();
            return Ok("withdrawn");
        }
        if let Some(active) = active.as_ref().filter(|a| a.request_id.as_deref() == Some(request_id)) {
            active.turn.abort();
            Ok("cancelling")
        } else {
            Ok("idle")
        }
    }

    #[cfg(test)]
    pub(crate) fn try_reserve_turn(&self, prepared: &PreparedChatTurn) -> bool {
        let Ok(_history_guard) = self.prompt_lock.try_lock() else {
            return false;
        };
        let mut active = self.active_turn.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() {
            return false;
        }
        *active = Some(ActiveTurn {
            request_id: prepared.request_id.clone(),
            turn: prepared.agent_turn.clone(),
        });
        true
    }

    #[cfg(test)]
    pub(crate) async fn run_test_turn(&self, input: &str) -> anyhow::Result<()> {
        let parts = vec![ChatContentPart::text(input)];
        let prepared = self.prepare_turn_with_attachments(input, parts.clone(), Vec::new());
        self.run_test_prepared(prepared, parts).await
    }

    #[cfg(test)]
    pub(crate) async fn run_test_prepared(
        &self,
        prepared: PreparedChatTurn,
        model_parts: Vec<ChatContentPart>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.execution.is_none(), "ordinary chat cannot start work execution");
        let mut idle_flush = IdleNoticeFlushGuard::new(self);
        let outcome = {
            let guard = self.prompt_lock.lock().await;
            self.run_prepared_locked(prepared, model_parts, guard).await
        };
        idle_flush.disarm();
        self.flush_deferred_work_notices_if_idle().await;
        outcome
    }

    pub(crate) fn try_lock_history(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let guard = self.prompt_lock.try_lock().ok()?;
        (!self.has_active_turn()).then_some(guard)
    }

    pub(crate) async fn lock_operation(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.prompt_lock.lock().await
    }

    pub(crate) async fn run_queued(
        &self,
        prepared: PreparedChatTurn,
        input: crate::harness::inbox::InputEnvelope,
        stop: tokio_util::sync::CancellationToken,
        change: tokio::sync::watch::Receiver<u64>,
    ) -> anyhow::Result<()> {
        let mut idle_flush = IdleNoticeFlushGuard::new(self);
        let outcome = self
            .run_queued_inner(prepared, input, stop, change)
            .await;
        idle_flush.disarm();
        self.flush_deferred_work_notices_if_idle().await;
        outcome
    }

    async fn run_queued_inner(
        &self,
        mut prepared: PreparedChatTurn,
        input: crate::harness::inbox::InputEnvelope,
        stop: tokio_util::sync::CancellationToken,
        mut change: tokio::sync::watch::Receiver<u64>,
    ) -> anyhow::Result<()> {
        use crate::harness::inbox::{self, Claim, Delivery};
        let (session, message) = (input.receipt.session_id.clone(), input.receipt.message_id.clone());
        loop {
            let guard = tokio::select! {
                biased;
                _ = stop.cancelled() => anyhow::bail!("daemon stopped before input claim"),
                guard = self.prompt_lock.lock() => guard,
                // A withdrawal must not wait for whoever holds the session lock.
                status = change.changed() => {
                    status?;
                    let receipt = inbox::receipt(&self.store.shared_state(), &session, &message)?;
                    if receipt.is_some_and(|r| r.delivery == Delivery::Withdrawn) {
                        anyhow::bail!("cancelled before queued input started");
                    }
                    continue;
                }
            };
            let state = self.store.shared_state();
            let claim = {
                let mut active = self.active_turn.lock().unwrap_or_else(|e| e.into_inner());
                let claim = inbox::claim_turn(state, &input)?;
                if matches!(claim, Claim::Start(_)) {
                    *active = Some(ActiveTurn {
                        request_id: prepared.request_id.clone(),
                        turn: prepared.agent_turn.clone(),
                    });
                }
                claim
            };
            match claim {
                Claim::Start(human) => {
                    prepared.bind_human_input(human);
                    self.inbox_change.send_modify(|n| *n = n.wrapping_add(1));
                    let result = self.run_prepared_locked(prepared, input.model, guard).await;
                    match &result {
                        Ok(()) => inbox::clear_payload(&self.store.shared_state(), &input.receipt)?,
                        Err(error) => {
                            if let Err(release) = inbox::abandon_start(&self.store.shared_state(), &session, &message) {
                                return Err(release.context(format!("releasing the session queue after: {error:#}")));
                            }
                        }
                    }
                    self.wake_input_waiters();
                    return result;
                }
                Claim::Delivered => return Ok(()),
                Claim::Withdrawn => anyhow::bail!("cancelled before queued input started"),
                Claim::Wait => {}
            }
            drop(guard);
            tokio::select! {
                biased;
                _ = stop.cancelled() => anyhow::bail!("daemon stopped before input claim"),
                status = change.changed() => status?,
            }
        }
    }

    async fn flush_deferred_work_notices_if_idle(&self) {
        #[cfg(feature = "feature-work")]
        if self.execution.is_none() {
            if let Some(intake) = self.work_intake.get() {
                if let Err(error) = intake
                    .flush_pending_notices_if_idle(&self.session_id, || self.is_busy())
                    .await
                {
                    tracing::warn!(
                        session = %self.session_id,
                        %error,
                        "failed to flush deferred work return notices"
                    );
                }
            }
        }
    }

    pub(crate) fn wake_input_waiters(&self) {
        self.inbox_change.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(crate) fn subscribe_queue(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inbox_change.subscribe()
    }

    async fn run_prepared_locked(
        &self,
        prepared: PreparedChatTurn,
        parts: Vec<ChatContentPart>,
        _guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> anyhow::Result<()> {
        let _active_turn = ActiveTurnGuard::install(
            &self.active_turn,
            &prepared.agent_turn,
            prepared.request_id.clone(),
        );
        self.last_active.store(
            chrono::Utc::now().timestamp() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );

        let PreparedChatTurn {
            selection,
            human_input,
            mut context,
            mut initial_turn,
            agent_turn,
            canonical_user_parts,
            route_decision,
            ..
        } = prepared;
        let resolved_decision = if context.topic_id.is_none() {
            let user_text = content_parts_text(&canonical_user_parts);
            let decision = self
                .route_inbound_topic(&user_text, None, initial_turn.reply_to_item_id.clone())
                .await?;
            context.topic_id = Some(decision.focus_topic_id);
            initial_turn.topic_id = Some(decision.focus_topic_id);
            Some(decision)
        } else {
            if initial_turn.topic_id.is_none() {
                initial_turn.topic_id = context.topic_id;
            }
            route_decision
        };
        if let (Some(topic_id), Some(first_item)) = (initial_turn.topic_id, initial_turn.items.first()) {
            let _ = self
                .topics
                .bind_item(&self.session_id, &first_item.item_id, topic_id);
        }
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

        let run_context = context.clone();
        let run = match self.run_engine.begin(context).await {
            Ok(run) => run,
            Err(error) => {
                let completed_at_ts = now_u64();
                initial_turn.status = ConversationStatus::Failed;
                initial_turn.completed_at_ts = Some(completed_at_ts);
                initial_turn.elapsed_ms = Some(completed_at_ts.saturating_sub(initial_turn.started_at_ts));
                initial_turn.error = Some(error.to_string());
                // The run never started, so it never opened a turn: this records
                // its outcome as a standalone record.
                let outcome = crate::runtime::context::turn_outcome(
                    ConversationStatus::Failed,
                    initial_turn.error.as_deref(),
                    None,
                    initial_turn.elapsed_ms,
                )?;
                if let Err(close) = self.context.close_turn(&run_context, outcome, None).await {
                    tracing::warn!(run_id = %turn_id, error = %close, "could not record the failed turn start");
                }
                let _ = self.conversation_tx.send(ConversationEvent::TurnCompleted {
                    session_id: self.session_id.clone(),
                    run_id: turn_id.clone(),
                    status: ConversationStatus::Failed,
                    completed_at_ts,
                    error: initial_turn.error.clone(),
                    usage: None,
                });
                return Err(error);
            }
        };
        if let Some(human) = &human_input {
            crate::harness::inbox::entered_run(
                &self.store.shared_state(),
                &self.session_id,
                human.message_id(),
            )?;
        }
        self.execute_and_finalize(
            run,
            TurnExecutionInput {
                selection,
                human_input,
                round: None,
                model_parts: parts,
                canonical_user_parts,
                initial_turn,
                route_decision: resolved_decision,
            },
            &agent_turn,
        )
        .await
    }

    async fn execute_and_finalize(
        &self,
        mut run: RunGuard,
        input: TurnExecutionInput,
        agent_turn: &AgentTurn,
    ) -> anyhow::Result<()> {
        let turn_id = run.context().run_id.clone();
        let mut execution_state = TurnExecutionState {
            recorded_turn: Some(input.initial_turn.clone()),
            terminal_event: None,
        };
        let execution = self.execute_turn(&mut run, input, agent_turn, &mut execution_state).await;
        let attempt = self.harness.ledger().current(&turn_id)?;
        if attempt.as_ref().is_some_and(|a| !a.phase.is_terminal() || a.handoff.is_some()) {
            anyhow::bail!("needs_reconciliation: {turn_id}");
        }
        if execution.is_err()
            && attempt.as_ref().is_some_and(|a| a.phase == crate::harness::ledger::AttemptPhase::Settled)
        {
            return execution;
        }
        let execution_error = execution.err();
        let finalization = match execution_error.as_ref() {
            None => run.complete().await,
            Some(error) => {
                run.fail(stop_cause(agent_turn, attempt.as_ref(), error), &error.to_string()).await
            }
        };
        let durable_run = self
            .run_engine
            .get_run(&turn_id)?
            .ok_or_else(|| anyhow::anyhow!("terminal run '{turn_id}' is not durable"))?;
        let terminal_event = self.commit_terminal_turn(&durable_run, &mut execution_state).await?;
        if let Some(attempt) = attempt {
            if finalization.is_ok() && attempt.work.is_none() {
                self.harness.ledger().ack_projection(&attempt.key)?;
            }
        }
        let _ = self.conversation_tx.send(terminal_event);
        match (execution_error, finalization.err()) {
            (None, None) => Ok(()),
            (Some(e), None) | (None, Some(e)) => Err(e),
            (Some(e), Some(fe)) => Err(anyhow::anyhow!("{e}; additionally failed to finalize run: {fe}")),
        }
    }

    async fn execute_turn(
        &self,
        run: &mut RunGuard,
        input: TurnExecutionInput,
        agent_turn: &AgentTurn,
        execution: &mut TurnExecutionState,
    ) -> anyhow::Result<()> {
        let chat_workspace_root = if input.round.is_none() {
            self.resolve_effective_workspace(run.context().topic_id)?
        } else {
            None
        };
        run.begin_step(RunPhase::Prepare)?;
        ensure_turn_not_aborted(agent_turn)?;
        let (history, epoch) = if input.round.is_some() {
            self.context.restore_before_execution(run.context()).await?
        } else if run.context().topic_id.is_some() {
            self.context
                .restore_turn_window_with_topic(run.context(), input.route_decision.as_ref())
                .await?
        } else {
            self.context.restore_window_at_epoch(&self.session_id).await?
        };
        self.agent.restore_model_window(history).await;
        let round = match &input.round {
            Some(round) => Some(crate::harness::round::Round {
                owner: round.owner.as_ref(),
                input: &round.input,
                lease: self
                    .execution
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("work scope is missing"))?
                    .handle(),
            }),
            None => None,
        };
        let context = if let Some(round) = &round {
            self.context
                .begin_execution(round.input, &round.lease, input.initial_turn, Some(self.conversation_tx.clone()))
                .await?
        } else {
            let ctx = self
                .context
                .begin_turn(
                    run.context().clone(),
                    input.canonical_user_parts.clone(),
                    input.initial_turn,
                    Some(self.conversation_tx.clone()),
                )
                .await?;
            ctx.set_route_decision(input.route_decision);
            ctx
        };
        context.window_epoch.store(epoch, std::sync::atomic::Ordering::SeqCst);
        let _human_lease = input
            .human_input
            .as_ref()
            .map(|receipt| {
                context.authorize_user(
                    receipt,
                    self.feature_scope(),
                    agent_turn.abort_handle(),
                    self.feature_snapshot.as_ref().clone(),
                )
            })
            .transpose()?;
        ensure_turn_not_aborted(agent_turn)?;
        run.complete_step()?;

        let model_context = run.begin_step(RunPhase::AgentLoop)?;
        let chat = round.is_none();
        let prefixes = if chat { self.chat_prefixes(&model_context) } else { Vec::new() };
        let result = self
            .harness
            .execute(crate::harness::TurnRequest {
                selection: input.selection,
                chat_workspace_root,
                run: model_context,
                turn: agent_turn,
                agent: &self.agent,
                context: context.clone(),
                canonical: &input.canonical_user_parts,
                model_parts: input.model_parts,
                prefixes,
                recall_memory: chat && self.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY),
                round,
            })
            .await;
        let (turn, terminal) = context.projected_turn().await;
        execution.recorded_turn = Some(match &result {
            Ok(Some(external)) => {
                self.agent.restore_model_window(self.context.restore_window(&self.session_id).await?).await;
                external.clone()
            }
            _ => turn,
        });
        execution.terminal_event = terminal;
        match &result {
            Ok(_) => run.complete_step()?,
            Err(error) => {
                let attempt = self.harness.ledger().current(&run.context().run_id)?;
                run.fail_step(stop_cause(agent_turn, attempt.as_ref(), error), &error.to_string())?
            }
        }
        run.begin_step(RunPhase::Commit)?;
        if self.store.work_session_owner(&self.session_id)?.is_none() {
            self.store.record_chat_activity(&self.session_id).await?;
        }
        run.complete_step()?;
        result?;
        self.metrics.inc_turns();
        Ok(())
    }

    /// What a chat turn's model sees ahead of the user's words: the board of
    /// the session's other topics, each linked Work tagged with the version
    /// this session was shown, then the prompt runtime's ephemeral parts.
    fn chat_prefixes(&self, run: &RunContext) -> Vec<ChatContentPart> {
        let prompt = self.prompts.render(
            &self.feature_snapshot,
            &PromptRequest { session_id: run.session_id.clone(), topic_id: run.topic_id },
        );
        let board = run.topic_id.and_then(|focus| {
            #[cfg(feature = "feature-work")]
            let presented_works = self
                .work_intake
                .get()
                .map(|intake| intake.presented_work_tags(&run.session_id))
                .unwrap_or_default();
            #[cfg(not(feature = "feature-work"))]
            let presented_works = std::collections::HashMap::new();
            self.context.render_ephemeral_topics_board(&run.session_id, focus, &presented_works)
        });
        board.into_iter().chain(prompt.ephemeral).map(ChatContentPart::text).collect()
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
                anyhow::bail!("run '{}' has no durable terminal decision", durable_run.run_id)
            }
        };
        let mut turn = execution_state
            .recorded_turn
            .take()
            .ok_or_else(|| anyhow::anyhow!("conversation run '{}' has no view", durable_run.run_id))?;
        let (projected_completed_at, usage) = match execution_state.terminal_event.take() {
            Some(ConversationEvent::TurnCompleted { completed_at_ts, usage, .. }) => {
                (Some(completed_at_ts), usage)
            }
            _ => (None, None),
        };
        let completed_at_ts = projected_completed_at.or(durable_run.completed_at_ts).unwrap_or_else(now_u64);
        let terminal_error = match status {
            ConversationStatus::Completed => None,
            ConversationStatus::Failed | ConversationStatus::Cancelled => durable_run
                .error
                .clone()
                .or_else(|| Some("turn terminated".to_string())),
            ConversationStatus::Running | ConversationStatus::Interrupted => unreachable!(),
        };
        crate::runtime::conversation::finish_turn(&mut turn, status, completed_at_ts, terminal_error.clone());
        if let Some(topic_id) = turn.topic_id.or(durable_run.topic_id) {
            turn.topic_id = Some(topic_id);
            let item_ids: Vec<String> = turn.items.iter().map(|i| i.item_id.clone()).collect();
            let _ = self.topics.bind_items(&self.session_id, &item_ids, topic_id);
        }
        let outcome = crate::runtime::context::turn_outcome(
            status,
            terminal_error.as_deref(),
            usage.as_ref(),
            turn.elapsed_ms,
        )?;
        // A non-chat turn's final view is its presentation; a chat turn projects
        // from its records.
        let presentation = (turn.run_kind != RunKind::Chat).then_some(&turn);
        self.context
            .close_turn(&durable_run.context(), outcome, presentation)
            .await?;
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

fn reap_finished_tasks(tasks: &mut JoinSet<()>, label: &str) {
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result {
            tracing::warn!("{label} task panicked: {error}");
        }
    }
}

/// A turn is cancelled when its caller aborted it, the agent loop stopped on a
/// cancellation, or its harness attempt ended cancelled; every other error fails it.
fn stop_cause(
    turn: &AgentTurn,
    attempt: Option<&crate::harness::ledger::AttemptRecord>,
    error: &anyhow::Error,
) -> crate::runtime::run::StopCause {
    use crate::llm::providers::agent_loop::ControlledStop;
    let loop_cancelled = error
        .chain()
        .any(|cause| cause.downcast_ref::<ControlledStop>() == Some(&ControlledStop::Cancelled));
    let attempt_cancelled =
        attempt.is_some_and(|a| a.phase == crate::harness::ledger::AttemptPhase::Cancelled);
    if turn.is_aborted() || loop_cancelled || attempt_cancelled {
        crate::runtime::run::StopCause::Cancelled
    } else {
        crate::runtime::run::StopCause::Failed
    }
}

fn ensure_turn_not_aborted(turn: &AgentTurn) -> anyhow::Result<()> {
    anyhow::ensure!(!turn.is_aborted(), "aborted by caller");
    Ok(())
}

struct ActiveTurnGuard<'a> {
    slot: &'a std::sync::Mutex<Option<ActiveTurn>>,
    abort_handle: Arc<std::sync::atomic::AtomicBool>,
}

impl<'a> ActiveTurnGuard<'a> {
    fn install(
        slot: &'a std::sync::Mutex<Option<ActiveTurn>>,
        turn: &AgentTurn,
        request_id: Option<String>,
    ) -> Self {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveTurn {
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
        let mut active = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_ref().is_some_and(|a| Arc::ptr_eq(&a.turn.abort_handle(), &self.abort_handle)) {
            *active = None;
        }
    }
}

struct IdleNoticeFlushGuard<'a> {
    session: &'a SessionAgent,
    armed: bool,
}

impl<'a> IdleNoticeFlushGuard<'a> {
    fn new(session: &'a SessionAgent) -> Self {
        Self {
            session,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for IdleNoticeFlushGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(feature = "feature-work")]
        if self.session.execution.is_none() && !self.session.is_busy() {
            if let (Some(intake), Ok(handle)) = (
                self.session.work_intake.get().cloned(),
                tokio::runtime::Handle::try_current(),
            ) {
                let sid = self.session.session_id.clone();
                handle.spawn(async move {
                    if let Err(error) = intake.flush_pending_notices(&sid).await {
                        tracing::warn!(
                            session = %sid,
                            %error,
                            "failed to flush deferred work return notices on turn drop"
                        );
                    }
                });
            }
        }
    }
}

struct TurnGuard<'a> {
    metrics: &'a Metrics,
    turn_id: &'a str,
    session_id: &'a str,
}

impl<'a> TurnGuard<'a> {
    fn new(metrics: &'a Metrics, turn_id: &'a str, session_id: &'a str) -> Self {
        Self { metrics, turn_id, session_id }
    }
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.metrics.turn_finished();
        tracing::info!(turn_id = %self.turn_id, session_id = %self.session_id, "turn finished");
    }
}

async fn drain_tasks(tasks: &tokio::sync::Mutex<JoinSet<()>>, timeout: std::time::Duration, label: &str) {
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
                tracing::warn!("{label} tasks timed out ({completed} done, {} remaining); aborting", tasks.len());
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
                break;
            }
        }
    }
    tracing::info!("drained {completed} {label} task(s)");
}

pub struct Runtime {
    pub(crate) context: Arc<ContextCoordinator>,
    pub(crate) topics: Arc<crate::runtime::topic::TopicRegistry>,
    pub(crate) topic_router: Arc<crate::runtime::topic::TopicRouter>,
    router: Arc<crate::llm::router::LlmRouter>,
    composition_cleanup: Mutex<Option<crate::composition::CompositionCleanup>>,
    bundle_name: &'static str,
    compiled_features: &'static [&'static str],
    pub(crate) store: Arc<RuntimeStore>,
    pub(crate) graph_engine: Option<Arc<GraphEngine>>,
    pub(crate) mcp_manager: Option<Arc<McpClientManager>>,
    pub(crate) skills: Arc<Vec<SkillPackage>>,
    pub(crate) llm_registry: Arc<LlmRegistry>,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) tool_registry: Arc<ToolRegistry>,
    paths: RuntimePaths,
    mcp_tool_bridge: Option<Arc<McpToolBridge>>,
    workspace_root: PathBuf,
    pub(crate) session_runtime: Arc<SessionRuntime>,
    pub(crate) session_sweeper: Arc<crate::runtime::session_purge::SessionSweeper>,
    #[cfg(feature = "feature-work")]
    work_services: Option<Arc<crate::composition::WorkRuntimeServices>>,
    turn_tasks: tokio::sync::Mutex<JoinSet<()>>,
    queue_recovered: tokio::sync::OnceCell<()>,
    pub(crate) queue_stop: tokio_util::sync::CancellationToken,
    pub(crate) sse_permits: Arc<tokio::sync::Semaphore>,
    distill_enabled: bool,
    control_events: crate::runtime::control_events::ControlEvents,
}

impl Runtime {
    #[cfg(feature = "feature-work")]
    pub fn work(&self) -> crate::work::WorkResult<&Arc<crate::work::WorkRuntime>> {
        if !self.feature_snapshot().contains_feature_id(crate::features::ORCHESTRATION_WORK) {
            return Err(crate::work::WorkError::FeatureUnavailable);
        }
        self.work_services
            .as_ref()
            .map(|s| &s.runtime)
            .ok_or(crate::work::WorkError::FeatureUnavailable)
    }

    #[cfg(feature = "feature-work")]
    pub(crate) fn work_intake(&self) -> Option<&Arc<crate::work::intake::WorkIntake>> {
        self.work_services.as_ref().map(|s| &s.intake)
    }

    pub fn context(&self) -> &Arc<ContextCoordinator> {
        &self.context
    }

    pub fn topics(&self) -> &Arc<crate::runtime::topic::TopicRegistry> {
        &self.topics
    }

    pub fn topic_router(&self) -> &Arc<crate::runtime::topic::TopicRouter> {
        &self.topic_router
    }

    pub fn router(&self) -> &Arc<crate::llm::router::LlmRouter> {
        &self.router
    }

    pub fn harness(&self) -> &Arc<crate::harness::AttemptCoordinator> {
        &self.session_runtime.harness
    }

    pub fn store(&self) -> &Arc<RuntimeStore> {
        &self.store
    }

    pub fn prompts(&self) -> &Arc<PromptRuntime> {
        self.session_runtime.prompts()
    }

    pub fn control_events(&self) -> &crate::runtime::control_events::ControlEvents {
        &self.control_events
    }

    pub async fn tool_contracts(&self) -> anyhow::Result<Vec<crate::runtime::graph::ToolContract>> {
        Ok(crate::composition::tool_contracts(&self.tool_registry, self.feature_snapshot())?)
    }

    pub fn bundle_name(&self) -> &'static str {
        self.bundle_name
    }

    pub(crate) fn compiled_features(&self) -> &'static [&'static str] {
        self.compiled_features
    }

    pub fn feature_snapshot(&self) -> &FeatureSnapshot {
        self.session_runtime.default_features()
    }

    pub fn skills(&self) -> &[SkillPackage] {
        self.skills.as_ref()
    }

    pub fn graph_engine(&self) -> anyhow::Result<&Arc<GraphEngine>> {
        self.graph_engine
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("orchestration/graph is not available in this bundle"))
    }

    pub fn mcp_manager(&self) -> anyhow::Result<&Arc<McpClientManager>> {
        self.mcp_manager
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("extension/mcp is not available in this bundle"))
    }

    pub async fn clear_chat_session_data(&self, session_id: &str) -> anyhow::Result<()> {
        self.topics.clear_session(session_id)?;
        self.store.clear_chat_session_data(session_id).await
    }

    /// Whether memories are being distilled now: the owner may have turned it off, or
    /// no route may be trusted with conversation content (routes change live).
    pub(crate) fn distillation_state(&self) -> miumiu_contracts::memory::DistillationState {
        use miumiu_contracts::memory::DistillationState;
        if !self.distill_enabled {
            return DistillationState::Disabled;
        }
        #[cfg(feature = "feature-memory")]
        if crate::memory::distill::distill_task(self.router.registry()).is_none() {
            return DistillationState::Unrouted;
        }
        DistillationState::Active
    }

    pub async fn start<B: crate::composition::Bundle>(paths: &RuntimePaths) -> anyhow::Result<Self> {
        let composition = crate::composition::CoreComposition::start::<B>(paths).await?;
        Self::attach_services::<B>(paths, composition).await
    }

    async fn attach_services<B: crate::composition::Bundle>(
        paths: &RuntimePaths,
        composition: crate::composition::CoreComposition,
    ) -> anyhow::Result<Self> {
        let crate::composition::CoreComposition {
            store,
            context,
            topics,
            topic_router,
            llm_registry,
            llm_router,
            sandbox,
            tools,
            metrics,
            sessions,
            session_sweeper,
            control_events,
            graph,
            skills,
            mcp,
            #[cfg(feature = "feature-work")]
            work: work_services,
            distill_enabled,
            cleanup,
        } = composition;
        let workspace_root = sandbox.root().to_path_buf();
        let mcp_manager = mcp.as_ref().map(|m| m.manager.clone());
        let mcp_tool_bridge = mcp.as_ref().map(|m| m.bridge.clone());
        let graph_engine = graph.as_ref().map(|g| g.engine.clone());

        let runtime = Self {
            #[cfg(feature = "feature-work")]
            work_services,
            composition_cleanup: Mutex::new(Some(cleanup)),
            bundle_name: B::name(),
            compiled_features: B::compiled_features(),
            store,
            context,
            topics,
            topic_router,
            router: llm_router,
            graph_engine,
            mcp_manager,
            skills,
            llm_registry,
            session_runtime: sessions,
            session_sweeper,
            metrics,
            tool_registry: tools,
            paths: paths.clone(),
            mcp_tool_bridge,
            workspace_root,
            turn_tasks: tokio::sync::Mutex::new(JoinSet::new()),
            queue_recovered: Default::default(),
            queue_stop: tokio_util::sync::CancellationToken::new(),
            sse_permits: Arc::new(tokio::sync::Semaphore::new(20)),
            control_events,
            distill_enabled,
        };

        let post_start = async {
            #[cfg(feature = "feature-workflow")]
            if let Some(graph) = &graph {
                let resumable: std::collections::HashSet<_> =
                    graph.recovery.resumable_run_ids.iter().cloned().collect();
                for run_id in &graph.recovery.recovered_run_ids {
                    if resumable.contains(run_id) {
                        graph.engine.authorize_graph_control(run_id)?;
                        let future = graph.engine.run_to_completion(run_id);
                        let run_id = run_id.clone();
                        tokio::spawn(async move {
                            if let Err(error) = future.await {
                                tracing::error!(run_id = %run_id, "failed to drive recovered graph run: {error}");
                            }
                        });
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;

        match post_start {
            Ok(()) => Ok(runtime),
            Err(error) => {
                if let Some(cleanup) = runtime.composition_cleanup.lock().await.take() {
                    if let Err(ce) = cleanup.shutdown().await {
                        return Err(anyhow::anyhow!("{error}; runtime startup cleanup failed: {ce}"));
                    }
                }
                Err(error)
            }
        }
    }

    pub async fn run_graph_op<F, Fut>(&self, run_id: String, op: F) -> anyhow::Result<GraphRun>
    where
        F: FnOnce(Arc<GraphEngine>, String) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<GraphRun>> + Send,
    {
        let engine = self.graph_engine()?.clone();
        tokio::spawn(async move {
            match op(engine.clone(), run_id.clone()).await {
                Ok(run) if run.run_id != run_id => anyhow::bail!(
                    "graph operator transition returned run '{}' while '{}' was requested",
                    run.run_id,
                    run_id
                ),
                Ok(run)
                    if matches!(
                        run.status,
                        GraphRunStatus::Planned
                            | GraphRunStatus::Running
                            | GraphRunStatus::Replanning
                    ) =>
                {
                    engine.run_to_completion(&run_id).await
                }
                result => result,
            }
        })
        .await
        .map_err(|error| anyhow::anyhow!("graph operator task failed: {error}"))?
    }

    pub fn reload_llm_config(&self, preserve_live_chat_route: bool) -> anyhow::Result<()> {
        use anyhow::Context;
        let raw = std::fs::read_to_string(&self.paths.config)
            .with_context(|| format!("failed to read config at {}", self.paths.config))?;
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", self.paths.config))?;
        let llm_cfg = crate::runtime::config::load_llm_config(&parsed)?;
        let catalog = crate::llm::catalog::load_catalog(&self.paths)?;
        let previous = preserve_live_chat_route
            .then(|| self.llm_registry.route_for(crate::llm::types::TaskType::Chat))
            .flatten();
        self.llm_registry.reload(catalog, &llm_cfg)?;
        if let Some(prev) = previous {
            let reloaded = self.llm_registry.route_for(crate::llm::types::TaskType::Chat);
            if reloaded.as_ref().is_none_or(|c| {
                (&c.provider, &c.model, c.reasoning_effort) != (&prev.provider, &prev.model, prev.reasoning_effort)
            }) {
                let _ = self.llm_registry.set_chat_route(&prev.provider, &prev.model, prev.reasoning_effort);
            }
        }
        Ok(())
    }

    pub async fn reload_config(&self) -> anyhow::Result<serde_json::Value> {
        use crate::runtime::config::{load_config, LoadConfigResult};
        let config = match load_config(&self.paths)? {
            LoadConfigResult::Ok(c) => c,
            LoadConfigResult::StubWritten { .. } => {
                anyhow::bail!("config stub written during reload — unexpected")
            }
        };
        let mut changes: Vec<&str> = Vec::new();
        let Some(mcp_manager) = self.mcp_manager.clone() else {
            anyhow::ensure!(
                config.mcp.servers.is_empty(),
                "extension/mcp is not available in this bundle"
            );
            return Ok(serde_json::json!({ "status": "ok", "changes": changes }));
        };
        let mcp_tool_bridge = self
            .mcp_tool_bridge
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("MCP runtime is missing its tool bridge"))?;

        let current_names: std::collections::HashSet<String> = mcp_manager
            .get_statuses()
            .await
            .into_iter()
            .map(|s| s.server_name)
            .collect();
        let desired = &config.mcp.servers;
        let to_connect: BTreeMap<String, McpServerConfig> = desired
            .iter()
            .filter(|(k, _)| !current_names.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !crate::composition::bundle::connect_mcp_batch(&mcp_manager, &to_connect).await.is_empty() {
            changes.push("mcp_connected");
        }
        for name in current_names.iter().filter(|n| !desired.contains_key(*n)) {
            if let Err(e) = mcp_manager.disconnect(name).await {
                tracing::warn!("failed to disconnect MCP server '{name}': {e}");
            } else {
                changes.push("mcp_disconnected");
            }
        }
        if mcp_tool_bridge.reconcile(&self.tool_registry).await?.changed() {
            changes.push("mcp_tools");
        }
        Ok(serde_json::json!({ "status": "ok", "changes": changes }))
    }

    pub async fn default_session(&self) -> anyhow::Result<Arc<SessionAgent>> {
        self.session_runtime.default_session().await
    }

    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    pub(crate) fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    pub(crate) async fn recover_chat_queue(self: &Arc<Self>) -> anyhow::Result<()> {
        self.queue_recovered
            .get_or_try_init(|| self.recover_chat_inputs())
            .await
            .map(|_| ())
    }

    async fn recover_chat_inputs(self: &Arc<Self>) -> anyhow::Result<()> {
        use crate::harness::inbox::{self, Delivery};
        let state = self.store.shared_state();
        // An input admitted while its session was being purged has nowhere to go.
        for session in inbox::sessions_with_inputs(&state)? {
            if self.context.is_purged(&session).await? {
                inbox::forget_session(&state, &session)?;
            }
        }
        let mut after = None;
        loop {
            let (rows, next) = inbox::projection_page(&state, after.as_deref())?;
            for input in rows {
                self.context.write_step_input(&input).await?;
            }
            let Some(next) = next else { break };
            after = Some(next);
        }
        let runs = RunEngine::new(self.store.clone());
        let mut after = None;
        loop {
            let (rows, next) = inbox::pending_page(&state, after.as_deref())?;
            for input in rows {
                if let Delivery::Turn { run_id } = &input.receipt.delivery {
                    let exists = runs.get_run(run_id)?.is_some()
                        || self.harness().ledger().snapshot(run_id)?.is_some();
                    inbox::recover_claim(&state, &input, exists)?;
                }
            }
            let Some(next) = next else { break };
            after = Some(next);
        }
        self.withdraw_unstarted_inputs().await
    }

    /// Inputs queued before a restart are not run on their own: the owner may have
    /// left since. They are withdrawn, and each affected session gets a notice
    /// asking to resend what is still wanted.
    async fn withdraw_unstarted_inputs(&self) -> anyhow::Result<()> {
        use crate::harness::inbox::{self, Delivery};
        use std::collections::BTreeMap;
        let state = self.store.shared_state();
        let mut unstarted: Vec<(String, String)> = Vec::new();
        let mut after = None;
        loop {
            let (rows, next) = inbox::pending_page(&state, after.as_deref())?;
            unstarted.extend(
                rows.into_iter()
                    .filter(|input| input.receipt.delivery == Delivery::Pending)
                    .map(|input| (input.receipt.session_id, input.receipt.request_id)),
            );
            let Some(next) = next else { break };
            after = Some(next);
        }
        let mut withdrawn: BTreeMap<String, usize> = BTreeMap::new();
        for (session, request) in unstarted {
            if inbox::withdraw(&state, &session, &request)? {
                *withdrawn.entry(session).or_default() += 1;
            }
        }
        for (session, count) in withdrawn {
            let mut notice = ConversationTurnRecord::new(
                &session,
                format!("restart-withdrawn-{}", uuid::Uuid::new_v4()),
                RunKind::Task,
                "",
            );
            notice.status = ConversationStatus::Completed;
            notice.items[0].content = ConversationItemContent::Notice {
                level: crate::runtime::conversation::NoticeLevel::Warning,
                text: format!(
                    "{count} message(s) queued before the daemon restarted were not run. Send them again if you still need them."
                ),
            };
            self.context.present_receipt(&notice, Vec::new()).await?;
        }
        Ok(())
    }

    pub async fn try_create_session(&self, id: &str) -> anyhow::Result<Arc<SessionAgent>> {
        self.session_runtime.try_create_session(id).await
    }

    pub async fn get_session(&self, id: &str) -> Option<Arc<SessionAgent>> {
        self.session_runtime.get_session(id).await
    }

    pub async fn open_session(&self, id: &str) -> anyhow::Result<Option<Arc<SessionAgent>>> {
        self.session_runtime.open_session(id).await
    }

    pub async fn drop_session(&self, id: &str) -> bool {
        self.session_runtime.drop_session(id).await
    }

    pub async fn session_count(&self) -> usize {
        self.session_runtime.session_count().await
    }

    pub async fn cleanup_idle_sessions(&self, idle_timeout: std::time::Duration) -> usize {
        self.session_runtime.cleanup_idle_sessions(idle_timeout).await
    }

    pub async fn spawn_tracked<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self.turn_tasks.lock().await;
        reap_finished_tasks(&mut tasks, "turn");
        tasks.spawn(future);
    }

    pub async fn abort_all_turns(&self) {
        tracing::info!("aborting all in-flight turns");
        self.session_runtime.abort_all().await;
    }

    pub async fn shutdown(&self, timeout: std::time::Duration) -> anyhow::Result<()> {
        anyhow::ensure!(!timeout.is_zero(), "shutdown timed out after {timeout:?}");
        tracing::info!("shutting down miumiu runtime");
        self.queue_stop.cancel();

        let started = std::time::Instant::now();
        self.abort_all_turns().await;
        #[cfg(feature = "feature-work")]
        let work_result = if let Some(work) = &self.work_services {
            work.driver
                .stop(std::time::Duration::min(timeout.mul_f64(0.3), std::time::Duration::from_secs(5)))
                .await
        } else {
            Ok(())
        };
        #[cfg(not(feature = "feature-work"))]
        let work_result: anyhow::Result<()> = Ok(());
        let remaining = timeout.saturating_sub(started.elapsed());
        let shutdown = async {
            let drain_timeout = std::time::Duration::min(timeout.mul_f64(0.4), std::time::Duration::from_secs(10));
            drain_tasks(&self.turn_tasks, drain_timeout, "turn").await;

            let driver_timeout = std::time::Duration::min(timeout.mul_f64(0.3), std::time::Duration::from_secs(8));
            if let Some(graph) = &self.graph_engine {
                if tokio::time::timeout(driver_timeout, graph.wait_for_idle_drivers()).await.is_err() {
                    let active_run_ids: Vec<_> = graph
                        .store()
                        .list_runs(usize::MAX)?
                        .into_iter()
                        .filter(|run| {
                            matches!(
                                run.value.status,
                                GraphRunStatus::Planned | GraphRunStatus::Running | GraphRunStatus::Replanning
                            )
                        })
                        .map(|run| run.value.run_id)
                        .collect();
                    for run_id in active_run_ids {
                        if let Err(error) = graph.cancel(&run_id).await {
                            tracing::warn!(run_id, "failed to cancel graph during shutdown: {error}");
                        }
                    }
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), graph.wait_for_idle_drivers()).await;
                }
            }
            if let Some(cleanup) = self.composition_cleanup.lock().await.take() {
                cleanup.shutdown().await.map_err(|e| anyhow::anyhow!("composition shutdown failed: {e}"))?;
            }
            Ok::<(), anyhow::Error>(())
        };

        match tokio::time::timeout(remaining, shutdown).await {
            Ok(result) => {
                result?;
                work_result
            }
            Err(_) => {
                tracing::warn!("shutdown timed out after {:?}", timeout);
                Err(anyhow::anyhow!("shutdown timed out after {timeout:?}"))
            }
        }
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::types::{AgentConfig, AgentEvent};
    use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
    use crate::llm::router::LlmRouterTrait;
    use crate::llm::types::{AssistantMessage, ChatMessage, ChatRequest, StopReason};
    use crate::runtime::run::RunStatus;
    use crate::tools::types::{ToolEffectContract, ToolOutcome};
    use async_trait::async_trait;
    use miumiu_contracts::model::ModelMessage;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex as StdMutex;

    enum MockMode {
        Ok { emit_tools: bool, capture_prompt: Option<Arc<StdMutex<Option<ModelMessage>>>>, answer: Option<&'static str> },
        BudgetStop(StopReason),
        FailCapture(Arc<StdMutex<Option<RunContext>>>),
        FailText(&'static str),
        AbortWait(Arc<tokio::sync::Notify>),
    }

    struct MockRouter(MockMode);

    #[async_trait]
    impl LlmRouterTrait for MockRouter {
        async fn chat(&self, _: ChatRequest) -> anyhow::Result<AssistantMessage> {
            anyhow::bail!("unused")
        }

        async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
            match &self.0 {
                MockMode::Ok { emit_tools, capture_prompt, answer } => {
                    let mut history = params.history;
                    if let Some(slot) = capture_prompt {
                        *slot.lock().unwrap() = Some(params.prompt.clone());
                        history.push(params.prompt);
                    }
                    if *emit_tools {
                        for ev in [
                            AgentEvent::ToolStart {
                                tool_name: "calendar.create".into(),
                                tool_call_id: "tool-outcome-1".into(),
                                arguments: serde_json::json!({"title": "Lunch"}),
                                effect_contract: ToolEffectContract::idempotent_write().with_idempotency_key_support(),
                            },
                            AgentEvent::ToolEnd {
                                tool_name: "calendar.create".into(),
                                tool_call_id: "tool-outcome-1".into(),
                                result: serde_json::json!({"eventId": "event-1"}).to_string(),
                                success: true,
                                outcome: ToolOutcome::Succeeded,
                                error: None,
                            },
                        ] {
                            if let Some(ctx) = &params.context {
                                ctx.emit(ev.clone()).await?;
                            }
                            let _ = params.events.send(ev);
                        }
                    }
                    if let Some(text) = answer {
                        let msg = ModelMessage::assistant(*text);
                        if let Some(ctx) = &params.context {
                            ctx.emit(AgentEvent::TextDelta { delta: (*text).into() }).await?;
                            ctx.finish_model(&msg).await?;
                        }
                        history.push(msg);
                    }
                    Ok(AgentRunOutput {
                        history,
                        stop_reason: StopReason::Stop,
                        usage: Default::default(),
                        compaction_summary: None,
                    })
                }
                MockMode::BudgetStop(reason) => {
                    let mut history = params.history;
                    history.push(params.canonical_prompt);
                    Ok(AgentRunOutput {
                        history,
                        stop_reason: reason.clone(),
                        usage: Default::default(),
                        compaction_summary: None,
                    })
                }
                MockMode::FailCapture(slot) => {
                    *slot.lock().unwrap() = params.run_context;
                    anyhow::bail!("scripted provider failure")
                }
                MockMode::FailText(text) => anyhow::bail!("{text}"),
                MockMode::AbortWait(entered) => {
                    entered.notify_one();
                    while !params.aborted.load(Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
                    let _ = params.events.send(AgentEvent::Error { message: "agent aborted".into() });
                    anyhow::bail!("agent aborted")
                }
            }
        }
    }

    fn paths_for_test(tmp: &tempfile::TempDir) -> RuntimePaths {
        RuntimePaths::resolve(tmp.path().to_str().unwrap())
    }

    fn write_test_config(paths: &RuntimePaths) {
        let root = serde_json::json!({
            "llm": {
                "providers": { "openai": { "apiKey": "stub", "baseUrl": "http://127.0.0.1:1" } },
                "routing": {
                    "chat": { "provider": "openai", "model": "gpt-4o" },
                    "general": { "provider": "openai", "model": "gpt-4o" }
                }
            },
            "agents": crate::runtime::config::AgentProfilesConfig::default()
        });
        std::fs::write(&paths.config, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    }

    async fn build_runtime(tmp: &tempfile::TempDir) -> Runtime {
        let paths = paths_for_test(tmp);
        paths.bootstrap_directories().unwrap();
        if !std::path::Path::new(&paths.config).exists() {
            write_test_config(&paths);
        }
        Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap()
    }

    fn test_session(runtime: &Runtime, id: &str, mode: MockMode) -> SessionAgent {
        let agent = Arc::new(Agent::new(Arc::new(MockRouter(mode)), runtime.tool_registry.clone(), AgentConfig::default()));
        build_session_agent(
            runtime.harness(),
            None,
            id,
            agent,
            &runtime.store,
            &runtime.context,
            &runtime.topics,
            &crate::runtime::topic::TopicRouter::new(runtime.topics.clone(), None),
            &Arc::new(RunEngine::new(runtime.store.clone())),
            runtime.prompts(),
            &runtime.metrics,
            #[cfg(feature = "feature-work")]
            Arc::new(std::sync::OnceLock::new()),
            Arc::new(crate::features::standard_snapshot()),
        )
    }

    fn queued_input(
        runtime: &Runtime,
        session: &str,
        id: &str,
        text: &str,
        kind: RunKind,
    ) -> crate::harness::inbox::InputEnvelope {
        let parts = vec![ChatContentPart::text(text)];
        let mut run = RunContext::chat(session, runtime.feature_snapshot());
        run.kind = kind;
        let admission = crate::runtime::chat_requests::ChatRequestReceipt {
            schema_version: 1,
            session_id: session.into(),
            message_id: format!("msg-{id}"),
            request_id: format!("req-{id}"),
            run,
            content_digest: crate::runtime::chat_requests::content_digest(&parts, &parts).unwrap(),
        };
        crate::harness::inbox::enqueue(
            crate::daemon::HumanMessageOrigin::for_test(),
            &runtime.store.shared_state(),
            crate::harness::inbox::InputKind::Followup,
            admission,
            parts.clone(),
            parts,
            Default::default(),
        )
        .unwrap()
        .record
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_that_fails_before_its_run_starts_does_not_block_the_queue() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&temp).await;
        let session = test_session(&runtime, "s", MockMode::Ok { emit_tools: false, capture_prompt: None, answer: None });
        // RunEngine::begin refuses a Work-kind run, after the input has been claimed.
        let failing = queued_input(&runtime, "s", "1", "first", RunKind::Work);
        let next = queued_input(&runtime, "s", "2", "second", RunKind::Chat);
        let stop = tokio_util::sync::CancellationToken::new();
        let run = |input: crate::harness::inbox::InputEnvelope| {
            session.run_queued(session.restore_queued(&input), input, stop.clone(), session.subscribe_queue())
        };
        assert!(run(failing).await.is_err());
        tokio::time::timeout(std::time::Duration::from_secs(20), run(next))
            .await
            .expect("the failed request kept the head of the queue")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inputs_queued_before_a_restart_are_withdrawn_with_a_notice_not_run() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = Arc::new(build_runtime(&temp).await);
        let input = queued_input(&runtime, "s", "1", "left behind", RunKind::Chat);
        runtime.recover_chat_queue().await.unwrap();
        let state = runtime.store.shared_state();
        let receipt = crate::harness::inbox::receipt(&state, "s", &input.receipt.message_id).unwrap().unwrap();
        assert_eq!(receipt.delivery, crate::harness::inbox::Delivery::Withdrawn);
        assert!(RunEngine::new(runtime.store.clone()).get_run(&input.admission.run.run_id).unwrap().is_none());
        let turns = runtime.context.conversation("s").await.unwrap();
        assert!(turns.iter().flat_map(|t| &t.items).any(|i| matches!(&i.content,
            ConversationItemContent::Notice { text, .. } if text.starts_with("1 message(s) queued before the daemon restarted"))));
    }

    /// A purge the last process confirmed in mmdb but did not finish loses its
    /// copies at the next start, before anything replays into the session, and
    /// its sweep resumes; an input that slipped in during a purge is dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_purge_finishes_at_the_next_start() {
        use crate::harness::inbox;
        let temp = tempfile::tempdir().unwrap();
        let runtime = Arc::new(build_runtime(&temp).await);
        for session in ["half-purged", "raced"] {
            runtime.store.record_chat_activity(session).await.unwrap();
            let run = RunContext::chat(session, runtime.feature_snapshot());
            runtime.context.append_once(&run, format!("{session}-said"), mmdb::context::HistoryKind::Notice, serde_json::json!({"said": session})).await.unwrap();
        }
        let queued = queued_input(&runtime, "half-purged", "1", "queued before the purge", RunKind::Chat);
        // "half-purged" stopped right after mmdb's purge; "raced" was purged and swept
        // completely before an input admitted alongside the purge arrived.
        runtime.context.purge_session("half-purged").await.unwrap();
        runtime.context.purge_session("raced").await.unwrap();
        while runtime.context.sweep_batch("raced").await.unwrap() == mmdb::context::SweepProgress::More {}
        let raced = queued_input(&runtime, "raced", "2", "admitted during the purge", RunKind::Chat);
        runtime.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
        drop(runtime);

        let runtime = Arc::new(build_runtime(&temp).await);
        runtime.recover_chat_queue().await.unwrap();
        let state = runtime.store.shared_state();
        assert!(inbox::receipt(&state, "half-purged", &queued.receipt.message_id).unwrap().is_none());
        assert!(inbox::receipt(&state, "raced", &raced.receipt.message_id).unwrap().is_none());
        assert!(runtime.store.state().get("runtime.chat_sessions", "half-purged").unwrap().is_none());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !runtime.context.pending_sweeps().await.unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the interrupted sweep resumes and finishes");
        drop(state);
        runtime.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawing_a_request_parked_on_the_session_lock_ends_it_at_once() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&temp).await;
        let session = test_session(&runtime, "s", MockMode::Ok { emit_tools: false, capture_prompt: None, answer: None });
        let input = queued_input(&runtime, "s", "1", "parked", RunKind::Chat);
        let held = session.lock_operation().await;
        let parked = session.run_queued(
            session.restore_queued(&input),
            input,
            tokio_util::sync::CancellationToken::new(),
            session.subscribe_queue(),
        );
        tokio::pin!(parked);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(200), &mut parked).await.is_err());
        assert_eq!(session.cancel_input_request("req-1").unwrap(), "withdrawn");
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), &mut parked)
            .await
            .expect("the withdrawn request waited for the session lock");
        assert!(ended.unwrap_err().to_string().contains("cancelled"));
        drop(held);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_keeps_session_order_and_does_not_revive_purged_sessions() {
        use crate::runtime::store::ChatSessionSummary;
        use mmdb::context::HistoryKind;
        use std::time::Duration;
        let temp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&temp).await;
        for id in ["older", "newer"] {
            runtime.store.record_chat_activity(id).await.unwrap();
            let run = RunContext::chat(id, runtime.feature_snapshot());
            runtime.context.append_once(&run, format!("{id}-seed"), HistoryKind::Notice, serde_json::json!({"seed": id})).await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let listed = |sessions: Vec<ChatSessionSummary>| -> Vec<(String, u64)> {
            sessions.into_iter().filter(|s| ["older", "newer"].contains(&s.session_id.as_str())).map(|s| (s.session_id, s.updated_at_ts)).collect()
        };
        let before = listed(runtime.store.list_chat_sessions(10).await.unwrap());
        assert_eq!(before.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["newer", "older"]);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
        drop(runtime);

        let runtime = build_runtime(&temp).await;
        assert_eq!(listed(runtime.store.list_chat_sessions(10).await.unwrap()), before);
        let preview = runtime.purge_preview("older").await.unwrap();
        runtime.purge_session("older", &preview.digest).await.unwrap();
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
        drop(runtime);

        let runtime = build_runtime(&temp).await;
        assert_eq!(listed(runtime.store.list_chat_sessions(10).await.unwrap()), before[..1].to_vec());
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_start_reconciles_native_dispatches_after_runtime_run_recovery() {
        use mmdb::context::{HistoryKind, MessageStatus};
        let temp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&temp).await;
        let run = RunContext::chat("native-restart", runtime.feature_snapshot());
        let engine = RunEngine::new(runtime.store.clone());
        let guard = engine.begin(run.clone()).await.unwrap();
        let running = engine.get_run(&run.run_id).unwrap().unwrap();
        drop(guard);
        runtime.store.put_state("runtime.runs", run.run_id.as_bytes(), &running).unwrap();
        let active = runtime.context.begin_turn(run.clone(), vec![ChatContentPart::text("retain")],
            ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Chat, "retain"), None).await.unwrap();
        active.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
        for id in ["native-finished", "native-uncertain"] {
            active.emit(AgentEvent::ToolStart {
                tool_name: "write_once".into(), tool_call_id: id.into(),
                arguments: serde_json::json!({"operation": id}),
                effect_contract: ToolEffectContract::non_idempotent_write(),
            }).await.unwrap();
        }
        runtime.context.append(&run, format!("{}:tool:native-finished:result", run.run_id),
            HistoryKind::ToolResult { call_id: "native-finished".into(), outcome: mmdb::context::ToolOutcome::Succeeded },
            serde_json::to_value(AgentEvent::ToolEnd {
                tool_name: "write_once".into(), tool_call_id: "native-finished".into(),
                result: "durable result before projection".into(), success: true, outcome: ToolOutcome::Succeeded, error: None,
            }).unwrap()).await.unwrap();
        let orig = active.user.pin.clone();
        drop((active, engine));
        runtime.shutdown(std::time::Duration::from_secs(2)).await.unwrap();
        drop(runtime);

        let restarted = build_runtime(&temp).await;
        assert_eq!(RunEngine::new(restarted.store.clone()).get_run(&run.run_id).unwrap().unwrap().status, RunStatus::Interrupted);
        let outcome = |call_id: &'static str| {
            let (context, session) = (restarted.context.clone(), run.session_id.clone());
            async move {
                let (_, result) = context
                    .call(context.access(None, mmdb::Actor::System), move |store| store.tool_history(&session, call_id))
                    .await
                    .unwrap();
                match result.unwrap().history.unwrap().kind {
                    HistoryKind::ToolResult { outcome, .. } => outcome,
                    other => panic!("a result index references {other:?}"),
                }
            }
        };
        assert_eq!(outcome("native-uncertain").await, mmdb::context::ToolOutcome::EffectUnknown);
        assert_eq!(outcome("native-finished").await, mmdb::context::ToolOutcome::Succeeded);
        let history = restarted.context.history(&run.session_id, 0, 100).await.unwrap();
        assert!(history.entries.iter().any(|h| matches!(h.history.as_ref().unwrap().kind, HistoryKind::AssistantTerminal { status: MessageStatus::Interrupted, .. })));
        assert!(!restarted.context.read_payload(orig, 0, 8192).await.unwrap().bytes.is_empty());
        assert_eq!(restarted.context.recover_interrupted(restarted.harness().ledger()).await.unwrap(), 0);
        // The turn closed as interrupted, after the records that settled it.
        let entries = &history.entries;
        let close = entries.iter().position(|h| h.history.as_ref().unwrap().event_id == format!("{}:close", run.run_id)).unwrap();
        let settled = entries.iter().rposition(|h| matches!(h.history.as_ref().unwrap().kind, HistoryKind::ToolResult { .. } | HistoryKind::AssistantTerminal { .. })).unwrap();
        assert!(settled < close && close == entries.len() - 1);
        match restarted.context.turn_state(&run.session_id, &run.run_id).await.unwrap() {
            Some(mmdb::context::TurnState::Closed(summary)) => assert_eq!(summary.outcome.status, mmdb::context::TurnStatus::Interrupted),
            other => panic!("expected the interrupted turn to be closed, got {other:?}"),
        }
        restarted.shutdown(std::time::Duration::from_secs(2)).await.unwrap();
        drop(restarted);

        // A second restart finds nothing left to settle or close.
        let again = build_runtime(&temp).await;
        assert_eq!(again.context.history(&run.session_id, 0, 100).await.unwrap().entries.len(), entries.len());
        assert_eq!(again.context.recover_interrupted(again.harness().ledger()).await.unwrap(), 0);
        again.shutdown(std::time::Duration::from_secs(2)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_and_restart_interrupted_turns_read_back_from_history_alone() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&temp).await;
        // A chat turn its user cancels.
        let entered = Arc::new(tokio::sync::Notify::new());
        let session = Arc::new(test_session(&runtime, "cancelled-session", MockMode::AbortWait(entered.clone())));
        let prep = session.prepare_turn_with_attachments("cancel this turn", vec![ChatContentPart::text("cancel this turn")], vec![]);
        let cancelled = prep.run_context().run_id.clone();
        let task = tokio::spawn({
            let s = session.clone();
            async move { s.run_test_prepared(prep, vec![ChatContentPart::text("cancel this turn")]).await }
        });
        entered.notified().await;
        assert!(session.cancel_active_turn());
        assert!(task.await.unwrap().is_err());
        drop(session);
        // A chat turn the process dies in, mid-answer.
        let run = RunContext::chat("crashed-session", runtime.feature_snapshot());
        let engine = RunEngine::new(runtime.store.clone());
        let guard = engine.begin(run.clone()).await.unwrap();
        let running = engine.get_run(&run.run_id).unwrap().unwrap();
        drop(guard);
        runtime.store.put_state("runtime.runs", run.run_id.as_bytes(), &running).unwrap();
        let active = runtime.context.begin_turn(run.clone(), vec![ChatContentPart::text("crash here")],
            ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Chat, "crash here"), None).await.unwrap();
        active.emit(AgentEvent::TextDelta { delta: "partial answer".into() }).await.unwrap();
        assert_eq!(runtime.store.get_conversation_turn("crashed-session", &run.run_id).await.unwrap().unwrap().status, ConversationStatus::Running);
        drop((active, engine));
        runtime.shutdown(std::time::Duration::from_secs(2)).await.unwrap();
        drop(runtime);

        let restarted = build_runtime(&temp).await;
        let turn = restarted.store.get_conversation_turn("cancelled-session", &cancelled).await.unwrap().unwrap();
        assert_eq!(turn.status, ConversationStatus::Cancelled);
        assert!(turn.completed_at_ts.is_some() && turn.error.is_some());
        assert!(turn.items.iter().all(|item| item.status != ConversationStatus::Running));
        let turn = restarted.store.get_conversation_turn("crashed-session", &run.run_id).await.unwrap().unwrap();
        assert_eq!(turn.status, ConversationStatus::Interrupted);
        assert!(turn.completed_at_ts.is_some() && turn.elapsed_ms.is_some());
        assert!(turn.items.iter().any(|item| matches!(&item.content, ConversationItemContent::AssistantMessage { text } if text == "partial answer")));
        assert!(turn.items.iter().all(|item| item.status != ConversationStatus::Running));
        let status = |id: &'static str| {
            let store = restarted.store.clone();
            async move { store.get_chat_session_summary(id).await.unwrap().unwrap().status }
        };
        assert_eq!((status("cancelled-session").await.as_str(), status("crashed-session").await.as_str()), ("cancelled", "interrupted"));
        restarted.shutdown(std::time::Duration::from_secs(2)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_skills_tools_and_session_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths_for_test(&tmp);
        paths.bootstrap_directories().unwrap();
        let skill_dir = std::path::Path::new(&paths.skills_dir).join("demo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "---\nname: demo-skill\ndescription: Test skill.\n---\n").unwrap();
        write_test_config(&paths);

        let runtime = Arc::new(Runtime::start::<crate::composition::DefaultBundle>(&paths).await.unwrap());
        assert_eq!(runtime.skills.iter().any(|s| s.name == "demo-skill"), runtime.feature_snapshot().contains_feature_id(crate::features::EXTENSION_SKILLS));
        let tools: std::collections::HashSet<_> = runtime.default_session().await.unwrap().agent.tool_definitions().into_iter().map(|t| t.name).collect();
        for (name, feat) in [("read", crate::features::WORKSPACE_READ), ("write", crate::features::WORKSPACE_WRITE), ("shell", crate::features::PROCESS_SHELL), ("web_search", crate::features::NETWORK_WEB), ("delegate", crate::features::ORCHESTRATION_DELEGATE)] {
            assert_eq!(tools.contains(name), runtime.feature_snapshot().contains_feature_id(feat));
        }

        let default_id = runtime.default_session().await.unwrap().session_id().to_owned();
        {
            // Pool lookup, concurrency, default singleton, drop, subscribe, reservation, and restart persistence
            let a = runtime.try_create_session("sess-a").await.unwrap();
            let b = runtime.try_create_session("sess-b").await.unwrap();
            assert!(!Arc::ptr_eq(&a.agent, &b.agent));
            assert!(Arc::ptr_eq(&a, &runtime.get_session("sess-a").await.unwrap()));
            assert!(matches!(b.agent.subscribe().try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)));
            assert!(default_id.starts_with("chat-"));
            assert!(Arc::ptr_eq(&runtime.default_session().await.unwrap(), &runtime.try_create_session(&default_id).await.unwrap()));
            assert!(runtime.drop_session("sess-b").await && runtime.get_session("sess-b").await.is_none() && !runtime.drop_session("sess-b").await);

            let barrier = Arc::new(tokio::sync::Barrier::new(4));
            let joined = futures::future::join_all((0..4).map(|_| {
                let (rt, b) = (runtime.clone(), barrier.clone());
                tokio::spawn(async move { b.wait().await; rt.try_create_session("same-id").await.unwrap() })
            })).await;
            assert!(joined.iter().all(|r| Arc::ptr_eq(r.as_ref().unwrap(), joined[0].as_ref().unwrap())));

            let first = a.prepare_turn_with_attachments("1", vec![ChatContentPart::text("1")], vec![]);
            let second = a.prepare_turn_with_attachments("2", vec![ChatContentPart::text("2")], vec![]);
            assert!(a.try_reserve_turn(&first) && !a.try_reserve_turn(&second) && a.cancel_active_turn() && first.is_aborted());
            assert!(runtime.shutdown(std::time::Duration::ZERO).await.unwrap_err().to_string().contains("shutdown timed out"));

            // Capacity and idle cleanup
            let pool_sessions = SessionRuntime::new(
                runtime.session_runtime.builder.clone(),
                SessionRuntimeDependencies {
                    harness: runtime.harness().clone(), context: runtime.context.clone(), store: runtime.store.clone(),
                    topics: runtime.topics.clone(), topic_router: runtime.topic_router.clone(),
                    run_engine: Arc::new(RunEngine::new(runtime.store.clone())), prompts: runtime.prompts().clone(),
                    metrics: runtime.metrics.clone(),
                },
                1,
            );
            let active = pool_sessions.try_create_session("active").await.unwrap();
            active.last_active.store(0, Ordering::Relaxed);
            let _active_guard = ActiveTurnGuard::install(&active.active_turn, &active.agent.new_turn(), None);
            assert!(pool_sessions.try_create_session("rejected").await.is_err());
            assert_eq!(pool_sessions.cleanup_idle_sessions(std::time::Duration::ZERO).await, 0);
            drop(_active_guard);
            drop(active);
            assert_eq!(pool_sessions.try_create_session("replacement").await.unwrap().session_id(), "replacement");
            assert!(pool_sessions.get_session("active").await.is_none());

            // History restore on reopen & drop
            let run = RunContext::chat(&default_id, runtime.feature_snapshot());
            let ctx = runtime.context.begin_turn(run.clone(), vec![ChatContentPart::text("persisted")], ConversationTurnRecord::new(&default_id, &run.run_id, RunKind::Chat, "persisted"), None).await.unwrap();
            ctx.finish_model(&ModelMessage::assistant("ok")).await.unwrap();
            ctx.emit(AgentEvent::Done { stop_reason: StopReason::Stop, usage: Default::default() }).await.unwrap();
        }
        let runtime_state = runtime.store.shared_state();
        runtime.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
        drop(runtime);
        assert_eq!(Arc::strong_count(&runtime_state), 1);
        drop(runtime_state);
        assert_ne!(paths.runtime_store_dir, paths.memory_store_dir);
        drop(mmdb::Database::open(&paths.memory_store_dir).unwrap());

        // The default session stays the same across a restart, history and all.
        let reopened = build_runtime(&tmp).await;
        let default = reopened.default_session().await.unwrap();
        assert_eq!(default.session_id(), default_id);
        assert!(default.agent.messages().await.iter().any(|m| matches!(m, ChatMessage::User(t) if t == "persisted")));
        drop(default);
        reopened.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turn_lifecycle_failures_budgets_context_and_receipts() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&tmp).await;
        let run_engine = RunEngine::new(runtime.store.clone());

        let failed_ctx = Arc::new(StdMutex::new(None));
        let fail_sess = test_session(&runtime, "durable-session", MockMode::FailCapture(failed_ctx.clone()));
        assert!(fail_sess.run_test_turn("exercise").await.unwrap_err().to_string().contains("scripted provider failure"));
        let ctx = failed_ctx.lock().unwrap().clone().unwrap();
        assert_eq!((run_engine.get_run(&ctx.run_id).unwrap().unwrap().status, ctx.step_id), (RunStatus::Failed, 2));
        assert_eq!(run_engine.list_steps(&ctx.run_id).unwrap().into_iter().map(|s| s.status).collect::<Vec<_>>(), vec![RunStatus::Completed, RunStatus::Failed, RunStatus::Completed]);

        // A provider error whose text mentions cancellation is still a failure: only an
        // abort or a cancelled agent loop cancels the run.
        let wording = test_session(&runtime, "cancel-wording", MockMode::FailText("upstream cancelled the request (aborted)"));
        let prep = wording.prepare_turn_with_attachments("go", vec![ChatContentPart::text("go")], vec![]);
        let wording_run = prep.run_context().run_id.clone();
        assert!(wording.run_test_prepared(prep, vec![ChatContentPart::text("go")]).await.is_err());
        assert_eq!(run_engine.get_run(&wording_run).unwrap().unwrap().status, RunStatus::Failed);

        // A personal memory reaches the model request and nothing that is kept.
        const REMEMBERED: &str = "the owner prefers oolong tea x7k";
        let body = mmdb::context::MemoryBody { class: mmdb::context::MemoryClass::Personal, text: REMEMBERED.into(), origin: mmdb::context::MemoryOrigin::Owner };
        runtime.context.database.context(runtime.context.access(None, mmdb::Actor::User)).unwrap()
            .save_memory(mmdb::OperationId::new(), mmdb::context::MemoryInput { body, sources: Vec::new() }).unwrap();
        let captured = Arc::new(StdMutex::new(None));
        let cap_sess = test_session(&runtime, "canonical-session", MockMode::Ok { emit_tools: true, capture_prompt: Some(captured.clone()), answer: Some("canonical answer") });
        let prep = cap_sess.prepare_turn_with_attachments("What is my name?", vec![ChatContentPart::text("What is my name?")], vec![]);
        let run_id = prep.run_context().run_id.clone();
        cap_sess.run_test_prepared(prep, vec![ChatContentPart::text("What is my name?")]).await.unwrap();
        let model_txt = ModelMessage::to_chat_messages(&[captured.lock().unwrap().clone().unwrap()])
            .into_iter().map(|m| m.text_for_storage()).collect::<Vec<_>>().join("\n");
        assert!(model_txt.contains("Context:") && model_txt.contains("What is my name?") && model_txt.contains(REMEMBERED));
        let persisted_txt = ModelMessage::to_chat_messages(&runtime.context.restore_window("canonical-session").await.unwrap())
            .into_iter().map(|m| m.text_for_storage()).collect::<Vec<_>>().join("\n");
        assert!(persisted_txt.contains("What is my name?") && persisted_txt.contains("canonical answer") && !persisted_txt.contains("Context:"));
        let session_history = runtime.context.history("canonical-session", 0, 100).await.unwrap().entries;
        let originals = futures::future::join_all(session_history.iter().map(|h| runtime.context.read_json(h))).await;
        assert!(originals.into_iter().flatten().all(|v| !v.to_string().contains(REMEMBERED)), "memories stay out of history");
        let calls = runtime.context.call(runtime.context.access(None, mmdb::Actor::System), move |store| store.turn_calls("canonical-session", &run_id, None, 10)).await.unwrap();
        assert!(matches!(calls.calls.as_slice(), [call] if call.call_id == "tool-outcome-1"
            && matches!(call.result.as_ref().and_then(|r| r.history.as_ref()).map(|h| &h.kind), Some(mmdb::context::HistoryKind::ToolResult { outcome: mmdb::context::ToolOutcome::Succeeded, .. }))));

        for reason in [StopReason::IterationLimit, StopReason::TokenBudget, StopReason::Deadline] {
            let sid = format!("budget-{reason}");
            let bs = test_session(&runtime, &sid, MockMode::BudgetStop(reason));
            let prep = bs.prepare_turn_with_attachments("needs answer", vec![ChatContentPart::text("needs answer")], vec![]);
            let rid = prep.run_context().run_id.clone();
            let mut events = bs.subscribe_conversation();
            assert!(bs.run_test_prepared(prep, vec![ChatContentPart::text("needs answer")]).await.is_err());
            assert_eq!(run_engine.get_run(&rid).unwrap().unwrap().status, RunStatus::Failed);
            assert!(matches!(std::iter::from_fn(|| events.try_recv().ok()).filter(|e| matches!(e, ConversationEvent::TurnCompleted { .. })).collect::<Vec<_>>().as_slice(),
                [ConversationEvent::TurnCompleted { status: ConversationStatus::Failed, .. }]));
        }
        runtime.shutdown(std::time::Duration::from_millis(100)).await.unwrap();
    }

    #[cfg(feature = "feature-memory")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn provider_augmentation_never_becomes_history_or_recall_query() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&tmp).await;
        const SKILL_ONLY: &str = "skill-only-preference-x9q";
        const NOTE: &str = "a saved note about skill-only-preference-x9q";
        let body = mmdb::context::MemoryBody { class: mmdb::context::MemoryClass::Knowledge, text: NOTE.into(), origin: mmdb::context::MemoryOrigin::Owner };
        runtime.context.database.context(runtime.context.access(None, mmdb::Actor::User)).unwrap()
            .save_memory(mmdb::OperationId::new(), mmdb::context::MemoryInput { body, sources: Vec::new() }).unwrap();
        let observed = Arc::new(StdMutex::new(None));
        let session = test_session(&runtime, "raw-user-memory", MockMode::Ok { emit_tools: false, capture_prompt: Some(observed.clone()), answer: Some("canonical answer") });
        let model_text = |observed: &StdMutex<Option<ModelMessage>>| ModelMessage::to_chat_messages(&[observed.lock().unwrap().clone().unwrap()])[0].text_for_storage();
        // The augmented text reaches the model but neither history nor the
        // knowledge match, which takes the user's own words.
        let prep = session.prepare_turn_with_attachments("What time is it?", vec![ChatContentPart::text("What time is it?")], vec![]);
        session.run_test_prepared(prep, vec![ChatContentPart::text(format!("Active skill 'test':\n{SKILL_ONLY}\n\nWhat time is it?"))]).await.unwrap();
        let model_txt = model_text(&observed);
        assert!(model_txt.contains(SKILL_ONLY) && !model_txt.contains(NOTE), "{model_txt}");
        let canonical = session.agent.messages().await.iter().map(ChatMessage::text_for_storage).collect::<Vec<_>>().join("\n");
        assert!(canonical.contains("What time is it?") && !canonical.contains(SKILL_ONLY));
        // The same note is recalled once the user names it.
        let asked = format!("What do you know about {SKILL_ONLY}?");
        let prep = session.prepare_turn_with_attachments(&asked, vec![ChatContentPart::text(&asked)], vec![]);
        session.run_test_prepared(prep, vec![ChatContentPart::text(&asked)]).await.unwrap();
        assert!(model_text(&observed).contains(NOTE));
        runtime.shutdown(std::time::Duration::from_millis(100)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborted_turn_commits_cancelled_conversation_and_context_before_event() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&tmp).await;
        let run_engine = RunEngine::new(runtime.store.clone());
        let entered = Arc::new(tokio::sync::Notify::new());
        let session = Arc::new(test_session(&runtime, "cancelled-session", MockMode::AbortWait(entered.clone())));
        let prep = session.prepare_turn_with_attachments("cancel this turn", vec![ChatContentPart::text("cancel this turn")], vec![]);
        let run_id = prep.run_context().run_id.clone();
        let mut events = session.subscribe_conversation();
        let task = tokio::spawn({
            let s = session.clone();
            async move { s.run_test_prepared(prep, vec![ChatContentPart::text("cancel this turn")]).await }
        });
        entered.notified().await;
        assert!(session.cancel_active_turn());
        assert!(task.await.unwrap().unwrap_err().to_string().contains("aborted"));
        assert_eq!(run_engine.get_run(&run_id).unwrap().unwrap().status, RunStatus::Cancelled);
        assert_eq!(run_engine.list_steps(&run_id).unwrap().into_iter().map(|s| s.status).collect::<Vec<_>>(), vec![RunStatus::Completed, RunStatus::Cancelled, RunStatus::Completed]);
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, ConversationEvent::TurnCompleted { status: ConversationStatus::Cancelled, .. })));
        runtime.shutdown(std::time::Duration::from_millis(100)).await.unwrap();
    }
}
