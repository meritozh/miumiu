//! Agent wrapper around the persisted model/tool loop.
//!
//! `Agent` keeps miumiu's public contract — `subscribe()` broadcast of
//! `AgentEvent`, `prompt`/`prompt_parts`, `abort`, `messages`, `reset_history`,
//! `tool_definitions` — and delegates the model→tool-call→result loop to
//! `LlmRouterTrait::run_agent`. The driver awaits durable context boundaries
//! while rig handles provider wire formats and streaming aggregation.
//!
//! Canonical conversation history is rig-native (`Vec<rig::Message>`) so the
//! loop round-trips losslessly across turns; we convert to `ChatMessage` only
//! at the `messages()` persistence boundary. The system prompt lives in
//! `AgentConfig` and is passed to rig as the preamble (not stored in history).
//!
//! Tool execution flows through `MiumiuTool` (in `tools::rig_bridge`), which
//! delegates to a feature-scoped `ToolRegistry` snapshot.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rig_core::completion::Message as RigMessage;
use tokio::sync::{broadcast, RwLock};

use crate::agent::types::{AgentConfig, AgentEvent, AgentTool};
use crate::llm::providers::agent_loop::{AgentRunControl, AgentRunParams};
use crate::llm::providers::convert::{
    chat_message_to_rig, is_orphan_tool_result, rig_messages_to_chat,
};
use crate::llm::router::LlmRouterTrait;
use crate::llm::types::{ChatContentPart, ChatMessage};
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;
use crate::tools::rig_bridge::list_tool_definitions;

const MAX_CONTEXT_MESSAGES: usize = 20;

#[derive(Clone)]
pub struct AgentTurn {
    terminal: Option<Arc<std::sync::Mutex<Option<AgentEvent>>>>,
    event_sender: broadcast::Sender<AgentEvent>,
    aborted: Arc<AtomicBool>,
}

impl AgentTurn {
    fn new() -> Self {
        Self {
            terminal: None,
            event_sender: broadcast::channel(1_024).0,
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.event_sender.subscribe()
    }

    pub fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    pub(crate) fn publish(&self, event: AgentEvent) {
        let _ = self.event_sender.send(event);
    }

    pub(crate) fn attempt_turn(&self) -> Self {
        Self {
            terminal: Some(Arc::default()),
            event_sender: self.event_sender.clone(),
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn take_terminal(&self) -> Option<AgentEvent> {
        self.terminal
            .as_ref()?
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    async fn finish(
        &self,
        context: Option<&Arc<crate::runtime::context::ContextTurn>>,
        event: AgentEvent,
    ) -> anyhow::Result<()> {
        if let Some(terminal) = &self.terminal {
            *terminal.lock().unwrap_or_else(|e| e.into_inner()) = Some(event);
        } else {
            if let Some(context) = context {
                context.emit(event.clone()).await?;
            }
            self.publish(event);
        }
        Ok(())
    }

    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.aborted.clone()
    }
}

pub struct Agent {
    /// rig-native conversation history (no preamble/system message).
    history: Arc<RwLock<Vec<RigMessage>>>,
    router: Arc<dyn LlmRouterTrait>,
    registry: Arc<ToolRegistry>,
    config: AgentConfig,
    event_sender: broadcast::Sender<AgentEvent>,
    aborted: Arc<AtomicBool>,
    /// Rolling summary of older conversation messages that were trimmed.
    /// Prepended to the system prompt so context is preserved across long
    /// conversations.
    conversation_summary: Arc<RwLock<Option<String>>>,
}

pub(crate) struct AgentHistorySnapshot {
    history: Vec<RigMessage>,
    conversation_summary: Option<String>,
}

impl Agent {
    pub fn new(
        router: Arc<dyn LlmRouterTrait>,
        registry: Arc<ToolRegistry>,
        config: AgentConfig,
    ) -> Self {
        // Generous capacity: rig streams token-level text + reasoning deltas
        // plus tool events onto this one channel, and some consumers (daemon
        // SSE, workflow) drain only after the turn completes.
        let (tx, _) = broadcast::channel(1024);
        Self {
            history: Arc::new(RwLock::new(Vec::new())),
            router,
            registry,
            config,
            event_sender: tx,
            aborted: Arc::new(AtomicBool::new(false)),
            conversation_summary: Arc::new(RwLock::new(None)),
        }
    }

    /// Installed by the execution owner before this Agent is shared.
    pub(crate) fn set_system_prompt(&mut self, prompt: String) {
        self.config.system_prompt = prompt;
    }

    /// Snapshot of currently exposed tool definitions.
    pub fn tool_definitions(&self) -> Vec<AgentTool> {
        list_tool_definitions(
            self.registry.clone(),
            self.config.feature_scope,
            &self.config.feature_snapshot,
        )
    }

    pub fn feature_scope(&self) -> crate::features::FeatureScopeId {
        self.config.feature_scope
    }

    pub fn registry(&self) -> Arc<ToolRegistry> {
        self.registry.clone()
    }
    pub(crate) fn run_budget(&self) -> &crate::agent::types::AgentRunBudget {
        &self.config.run_budget
    }

    pub(crate) async fn pinned_review_tools(
        &self,
        path: &std::path::Path,
        revision: &str,
    ) -> anyhow::Result<crate::tools::registry::ToolSetSnapshot> {
        crate::harness::git_tools::snapshot(
            path,
            revision,
            self.config.feature_scope,
            &self.config.feature_snapshot,
        )
        .await
    }

    pub(crate) fn bounded_tools(
        &self,
        workspace: Option<&std::path::Path>,
        read_only: bool,
    ) -> anyhow::Result<crate::tools::registry::ToolSetSnapshot> {
        if let Some(execution) = &self.config.execution {
            return Ok(self
                .registry
                .execution_snapshot(execution)
                .for_controlled_work(read_only));
        }
        let root = workspace
            .ok_or_else(|| anyhow::anyhow!("read-only review has no authorized workspace"))?;
        let sandbox = plugin_sandbox::Sandbox::new(root.into(), Default::default())?;
        let registry = ToolRegistry::new();
        let mut registrations = Vec::new();
        for tool in plugin_workspace::file_tools(sandbox) {
            if !read_only || tool.feature.as_str() == crate::features::WORKSPACE_READ {
                registrations.push(registry.register_scoped(
                    self.config.feature_scope,
                    crate::tools::native::bind(tool),
                )?);
            }
        }
        let snapshot = registry.snapshot(self.config.feature_scope, &self.config.feature_snapshot);
        anyhow::ensure!(
            !snapshot.list_tools().is_empty(),
            "workspace reading is not enabled for this profile"
        );
        Ok(snapshot)
    }

    pub fn new_turn(&self) -> AgentTurn {
        AgentTurn::new()
    }

    /// Run one conversational turn through the persisted model/tool driver,
    /// forwarding streamed events and retaining the resulting working window.
    pub async fn prompt(&self, user_input: &str) -> anyhow::Result<()> {
        let user_message = ChatMessage::User(user_input.to_string());
        self.prompt_message(user_message.clone(), user_message, None, None)
            .await
    }

    pub async fn prompt_parts(&self, user_parts: Vec<ChatContentPart>) -> anyhow::Result<()> {
        let user_message = ChatMessage::UserParts(user_parts);
        self.prompt_message(user_message.clone(), user_message, None, None)
            .await
    }

    pub async fn prompt_with_context(
        &self,
        user_input: &str,
        run_context: RunContext,
    ) -> anyhow::Result<()> {
        let user_message = ChatMessage::User(user_input.to_string());
        self.prompt_message(user_message.clone(), user_message, Some(run_context), None)
            .await
    }

    pub async fn prompt_parts_with_context(
        &self,
        user_parts: Vec<ChatContentPart>,
        run_context: RunContext,
    ) -> anyhow::Result<()> {
        let user_message = ChatMessage::UserParts(user_parts);
        self.prompt_message(user_message.clone(), user_message, Some(run_context), None)
            .await
    }

    /// Run a turn with request-only context prepended to the model prompt.
    ///
    /// The model sees `ephemeral_prefix_parts` followed by `user_parts`, but
    /// only the original `user_parts` become canonical conversation history.
    /// This keeps recalled memory and other per-turn context out of persisted
    /// messages and later compaction summaries.
    pub async fn prompt_parts_with_ephemeral_context(
        &self,
        user_parts: Vec<ChatContentPart>,
        ephemeral_prefix_parts: Vec<ChatContentPart>,
        run_context: RunContext,
    ) -> anyhow::Result<()> {
        self.prompt_parts_with_separate_model_input(
            user_parts.clone(),
            user_parts,
            ephemeral_prefix_parts,
            run_context,
        )
        .await
    }

    /// Run a turn where the provider receives augmented input but durable
    /// conversation history retains only the exact user-authored parts.
    pub async fn prompt_parts_with_separate_model_input(
        &self,
        canonical_user_parts: Vec<ChatContentPart>,
        model_user_parts: Vec<ChatContentPart>,
        ephemeral_prefix_parts: Vec<ChatContentPart>,
        run_context: RunContext,
    ) -> anyhow::Result<()> {
        let canonical_user_message = ChatMessage::UserParts(canonical_user_parts);
        let mut model_parts = ephemeral_prefix_parts;
        model_parts.extend(model_user_parts);
        self.prompt_message(
            ChatMessage::UserParts(model_parts),
            canonical_user_message,
            Some(run_context),
            None,
        )
        .await
    }

    /// Durable session entry point. Full history is in mmdb; the returned model
    /// messages are only the current working window.
    pub async fn prompt_parts_durable(
        &self,
        canonical_parts: Vec<ChatContentPart>,
        model_parts: Vec<ChatContentPart>,
        prefix: Vec<ChatContentPart>,
        run: RunContext,
        context: Arc<crate::runtime::context::ContextTurn>,
    ) -> anyhow::Result<()> {
        let mut input = prefix;
        input.extend(model_parts);
        self.prompt_message(
            ChatMessage::UserParts(input),
            ChatMessage::UserParts(canonical_parts),
            Some(run),
            Some(context),
        )
        .await
    }

    /// Durable entry point bound to the prepared request's cancellation and events.
    pub async fn prompt_parts_durable_with_turn(
        &self,
        turn: &AgentTurn,
        canonical_parts: Vec<ChatContentPart>,
        model_parts: Vec<ChatContentPart>,
        prefixes: Vec<ChatContentPart>,
        run: RunContext,
        context: Arc<crate::runtime::context::ContextTurn>,
    ) -> anyhow::Result<()> {
        let mut input = prefixes;
        input.extend(model_parts);
        self.prompt_message_with_turn(
            ChatMessage::UserParts(input),
            ChatMessage::UserParts(canonical_parts),
            Some(run),
            Some(context),
            turn,
        )
        .await
    }

    pub async fn restore_model_window(&self, messages: Vec<rig_core::completion::Message>) {
        *self.history.write().await = messages;
        *self.conversation_summary.write().await = None;
    }

    pub async fn prompt_parts_with_separate_model_input_for_turn(
        &self,
        canonical_user_parts: Vec<ChatContentPart>,
        model_user_parts: Vec<ChatContentPart>,
        ephemeral_prefix_parts: Vec<ChatContentPart>,
        run_context: RunContext,
        turn: &AgentTurn,
    ) -> anyhow::Result<()> {
        let canonical_user_message = ChatMessage::UserParts(canonical_user_parts);
        let mut model_parts = ephemeral_prefix_parts;
        model_parts.extend(model_user_parts);
        self.prompt_message_with_turn(
            ChatMessage::UserParts(model_parts),
            canonical_user_message,
            Some(run_context),
            None,
            turn,
        )
        .await
    }

    async fn prompt_message(
        &self,
        model_user_message: ChatMessage,
        canonical_user_message: ChatMessage,
        run_context: Option<RunContext>,
        context: Option<Arc<crate::runtime::context::ContextTurn>>,
    ) -> anyhow::Result<()> {
        self.aborted.store(false, Ordering::SeqCst);
        let turn = AgentTurn {
            terminal: None,
            event_sender: self.event_sender.clone(),
            aborted: self.aborted.clone(),
        };
        self.prompt_message_with_turn(
            model_user_message,
            canonical_user_message,
            run_context,
            context,
            &turn,
        )
        .await
    }

    async fn prompt_message_with_turn(
        &self,
        model_user_message: ChatMessage,
        canonical_user_message: ChatMessage,
        run_context: Option<RunContext>,
        context: Option<Arc<crate::runtime::context::ContextTurn>>,
        turn: &AgentTurn,
    ) -> anyhow::Result<()> {
        match (&self.config.execution, &run_context) {
            (Some(execution), Some(run)) => execution.validate_run(run)?,
            (None, run)
                if !run.as_ref().is_some_and(|r| {
                    r.work.is_some() || r.kind == crate::runtime::run::RunKind::Work
                }) => {}
            _ => anyhow::bail!("work execution requires its owning authority"),
        }
        let prompt = match chat_message_to_rig(&model_user_message) {
            Ok(message) => message,
            Err(error) => {
                let _ = turn.event_sender.send(AgentEvent::Error {
                    message: error.to_string(),
                });
                return Err(error);
            }
        };
        let canonical_prompt = match chat_message_to_rig(&canonical_user_message) {
            Ok(message) => message,
            Err(error) => {
                let _ = turn.event_sender.send(AgentEvent::Error {
                    message: error.to_string(),
                });
                return Err(error);
            }
        };

        let history = {
            let mut history = self.history.write().await;
            repair_tool_protocol_history(&mut history);
            history.clone()
        };
        let prior_history_len = history.len();

        // Build system prompt, appending the rolling conversation summary if
        // we have one (from prior message trims).
        let system_prompt = {
            let summary = self.conversation_summary.read().await;
            let mut prompt = self.config.system_prompt.clone();
            if let Some(s) = summary.as_deref() {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str("Earlier conversation summary:\n");
                prompt.push_str(s);
            }
            if prompt.is_empty() {
                None
            } else {
                Some(prompt)
            }
        };

        let model_prompt_value = serde_json::to_value(&prompt)?;
        let child = run_context.as_ref().is_some_and(|run| {
            run.work.is_some() && run.kind == crate::runtime::run::RunKind::Subagent
        });
        let budget = match context.as_ref().and_then(|ctx| ctx.native_attempt()) {
            Some(attempt) => attempt.grant.remaining_budget()?,
            None => self.config.run_budget.clone(),
        };
        let params = AgentRunParams {
            binding: None,
            continuation: None,
            system_prompt,
            history,
            prompt,
            canonical_prompt: canonical_prompt.clone(),
            registry: self.registry.clone(),
            control: Arc::new(AgentRunControl::with_execution(
                budget,
                self.config.execution.clone(),
            )),
            max_context_messages: MAX_CONTEXT_MESSAGES,
            max_context_tokens: self.config.max_context_tokens,
            aborted: turn.aborted.clone(),
            events: turn.event_sender.clone(),
            model_output_limit: 0, // Set by LlmRouter::run_agent after resolving the route
            feature_scope: self.config.feature_scope,
            feature_snapshot: self.config.feature_snapshot.clone(),
            run_context,
            context: context.clone(),
            replay_guard: Arc::new(AtomicBool::new(false)),
            model_context_limit: 0,
            model_input_limit: None,
            explicit_context_budget: self.config.max_context_tokens,
            additional_params: None,
        };

        match self.router.run_agent(params).await {
            Ok(output) => {
                if let Some(epoch_summary) = output.compaction_summary.as_deref() {
                    let mut summary = self.conversation_summary.write().await;
                    *summary = Some(match summary.take() {
                        Some(existing) if !existing.is_empty() => {
                            format!("{existing}\n\n{epoch_summary}")
                        }
                        _ => epoch_summary.to_string(),
                    });
                }
                {
                    // `output.history` is the full accumulated conversation
                    // (prior history + this turn).
                    let mut history = self.history.write().await;
                    *history = output.history;
                    if !output.canonical_prompt_applied && context.is_some() {
                        // A checkpoint may have changed the original index.
                        // Replace only the matching current request message.
                        if let Some(message) = history.iter_mut().rev().find(|message| {
                            serde_json::to_value(&**message).ok().as_ref()
                                == Some(&model_prompt_value)
                        }) {
                            *message = canonical_prompt.clone();
                        }
                    }
                    if context.is_none() {
                        if !output.canonical_prompt_applied {
                            restore_canonical_turn_prompt(
                                &mut history,
                                prior_history_len,
                                canonical_prompt.clone(),
                            );
                        }

                        // Capture messages that will be dropped so we can
                        // summarize them instead of losing context. We clone
                        // before trimming because both trim functions drop
                        // from the front (oldest first).
                        let pre_trim = history.clone();
                        let pre_trim_len = history.len();
                        let pre_trim_tokens = total_estimated_tokens(&history);

                        trim_history(&mut history, MAX_CONTEXT_MESSAGES);
                        if let Some(max_tokens) = self.config.max_context_tokens {
                            trim_history_by_tokens(&mut history, max_tokens);
                        }

                        // How many messages were actually dropped (count-based +
                        // token-based + orphan tool-result cleanup).
                        let dropped = pre_trim_len - history.len();
                        if dropped > 0 && pre_trim_tokens > 0 {
                            // Extract text from the messages that were removed.
                            // Since both trims drop from index 0, the dropped
                            // messages are exactly the first `dropped` entries
                            // in the pre-trim clone.
                            let dropped_msgs: Vec<String> = pre_trim
                                .iter()
                                .take(dropped)
                                .map(|m| {
                                    let role = match m {
                                        rig_core::completion::Message::User { .. } => "User",
                                        rig_core::completion::Message::Assistant { .. } => {
                                            "Assistant"
                                        }
                                        rig_core::completion::Message::System { .. } => "System",
                                    };
                                    format!("{role}: {}", message_text_estimate(m))
                                })
                                .collect();
                            let dropped_text = dropped_msgs.join("\n");
                            let dropped_tokens_est: usize = pre_trim
                                .iter()
                                .take(dropped)
                                .map(|m| estimate_tokens(&message_text_estimate(m)))
                                .sum();

                            // Trigger summarization in the background so it
                            // doesn't block the response.
                            let summary_store = self.conversation_summary.clone();
                            let router = self.router.clone();
                            let existing_summary = self.conversation_summary.read().await.clone();
                            tokio::spawn(async move {
                                let new_summary = summarize_dropped_messages(
                                    &router,
                                    &dropped_text,
                                    existing_summary.as_deref(),
                                )
                                .await;

                                let mut summary = summary_store.write().await;
                                match new_summary {
                                    Ok(text) if !text.is_empty() => {
                                        let timestamp = chrono::Utc::now().format("%Y-%m-%d %H:%M");
                                        let entry = format!(
                                            "[{timestamp}] Summary of condensed messages:\n{text}"
                                        );
                                        match summary.as_ref() {
                                            Some(existing) if !existing.is_empty() => {
                                                *summary = Some(format!("{existing}\n\n{entry}"));
                                            }
                                            _ => {
                                                *summary = Some(entry);
                                            }
                                        }
                                    }
                                    _ => {
                                        // Fallback: text-note heuristic if LLM
                                        // summarization fails or returns empty.
                                        let note = format!(
                                        "{} messages (est. {} tokens) were condensed from the earlier conversation.",
                                        dropped, dropped_tokens_est
                                    );
                                        let existing = summary.take().unwrap_or_default();
                                        let new_entry = format!(
                                            "{} {} condensed from earlier turns.",
                                            chrono::Utc::now().format("%Y-%m-%d %H:%M"),
                                            note
                                        );
                                        *summary = if existing.is_empty() {
                                            Some(new_entry)
                                        } else {
                                            Some(format!("{existing}\n{new_entry}"))
                                        };
                                    }
                                }
                                // Keep the summary bounded.
                                if let Some(s) = summary.as_mut() {
                                    if s.chars().count() > 4_000 {
                                        *s = s
                                            .chars()
                                            .rev()
                                            .take(4_000)
                                            .collect::<String>()
                                            .chars()
                                            .rev()
                                            .collect();
                                    }
                                }
                            });
                        }
                    }
                }
                let incomplete = match output.stop_reason {
                    ref reason if child && *reason != crate::llm::types::StopReason::Stop => {
                        Some("delegate ended without a complete response")
                    }
                    crate::llm::types::StopReason::ToolCalls => Some("iteration limit reached"),
                    crate::llm::types::StopReason::IterationLimit => {
                        Some("model iteration budget exhausted")
                    }
                    crate::llm::types::StopReason::TokenBudget => Some("token budget exhausted"),
                    crate::llm::types::StopReason::Deadline => Some("deadline reached"),
                    _ => None,
                };
                if let Some(reason) = incomplete {
                    let error = anyhow::anyhow!(
                        "agent {reason} before a final answer; completed tool results were retained for continuation"
                    );
                    let event = AgentEvent::Error {
                        message: error.to_string(),
                    };
                    turn.finish(context.as_ref(), event).await?;
                    return Err(error);
                }
                let event = AgentEvent::Done {
                    stop_reason: output.stop_reason,
                    usage: Some(output.usage),
                };
                turn.finish(context.as_ref(), event).await?;
                Ok(())
            }
            Err(error) => {
                if turn.is_aborted() && context.is_none() {
                    let mut history = self.history.write().await;
                    restore_canonical_turn_prompt(
                        &mut history,
                        prior_history_len,
                        canonical_prompt,
                    );
                }
                let event = AgentEvent::Error {
                    message: format!("{error:#}"),
                };
                turn.finish(context.as_ref(), event).await?;
                if let Some(context) = &context {
                    let (window, _) = context
                        .coordinator
                        .restore_turn_window_at_epoch(&context.run)
                        .await?;
                    self.restore_model_window(window).await;
                }
                Err(error)
            }
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.event_sender.subscribe()
    }

    pub fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    /// Expose the cooperative-cancellation flag so external code (e.g. the
    /// sub-agent registry) can register it for cross-agent abort propagation.
    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.aborted.clone()
    }

    pub async fn reset_history(&self) {
        self.history.write().await.clear();
        *self.conversation_summary.write().await = None;
    }

    pub(crate) async fn snapshot_history_state(&self) -> AgentHistorySnapshot {
        AgentHistorySnapshot {
            history: self.history.read().await.clone(),
            conversation_summary: self.conversation_summary.read().await.clone(),
        }
    }

    pub(crate) async fn restore_history_state(&self, snapshot: AgentHistorySnapshot) {
        *self.history.write().await = snapshot.history;
        *self.conversation_summary.write().await = snapshot.conversation_summary;
    }

    /// Restore text conversation history from persisted messages. Dynamic
    /// per-turn context and tool protocol messages are intentionally omitted:
    /// current context is injected again on the next turn, while persisted
    /// tool calls no longer contain the provider-native call structure needed
    /// to replay a valid tool-result pair.
    pub async fn restore_history(&self, messages: &[ChatMessage]) -> anyhow::Result<()> {
        let mut restored = Vec::new();
        for message in messages {
            let normalized = match message {
                ChatMessage::User(_) | ChatMessage::UserParts(_) => {
                    let stored = message.text_for_storage();
                    let text = strip_dynamic_context(&stored);
                    (!text.is_empty()).then(|| ChatMessage::User(text.to_string()))
                }
                ChatMessage::Assistant(text) => {
                    let text = text.trim().to_string();
                    (!text.is_empty()).then_some(ChatMessage::Assistant(text))
                }
                ChatMessage::AssistantParts(_) => {
                    let text = message.text_for_storage().trim().to_string();
                    (!text.is_empty()).then_some(ChatMessage::Assistant(text))
                }
                ChatMessage::System(_)
                | ChatMessage::Tool { .. }
                | ChatMessage::ToolParts { .. } => None,
            };
            if let Some(message) = normalized {
                restored.push(chat_message_to_rig(&message)?);
            }
        }
        trim_history(&mut restored, MAX_CONTEXT_MESSAGES);
        *self.history.write().await = restored;
        *self.conversation_summary.write().await = None;
        Ok(())
    }

    pub async fn remove_last_user_turn(&self) -> bool {
        let mut history = self.history.write().await;
        let Some(index) = history.iter().rposition(is_human_user_message) else {
            return false;
        };
        history.truncate(index);
        true
    }

    pub async fn compact_history(&self, keep_recent: usize) -> usize {
        let keep_recent = keep_recent.max(1);
        let dropped = {
            let mut history = self.history.write().await;
            if history.len() <= keep_recent {
                return 0;
            }
            compact_history_with_policy(&mut history, keep_recent, None)
        };

        let local_summary = local_compact_summary(&dropped);
        let mut summary = self.conversation_summary.write().await;
        *summary = match summary.take() {
            Some(existing) if !existing.is_empty() => {
                Some(format!("{existing}\n\n{local_summary}"))
            }
            _ => Some(local_summary),
        };
        dropped.len()
    }

    /// Conversation history as `ChatMessage`s for persistence/display. Prepends
    /// the configured system prompt; converts rig-native history.
    pub async fn messages(&self) -> Vec<ChatMessage> {
        let history = self.history.read().await;
        let mut out = Vec::new();
        if !self.config.system_prompt.is_empty() {
            out.push(ChatMessage::System(self.config.system_prompt.clone()));
        }
        out.extend(rig_messages_to_chat(&history));
        out
    }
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

/// Keep at most `max` history messages, dropping from the front. Then drop any
/// leading orphaned tool-result messages so the trimmed history never starts
/// with a tool result lacking its originating tool call.
fn trim_history(history: &mut Vec<RigMessage>, max: usize) {
    if history.len() > max {
        let excess = history.len() - max;
        history.drain(0..excess);
    }
    while history.first().is_some_and(is_orphan_tool_result) {
        history.remove(0);
    }
}

fn is_user_message(message: &RigMessage) -> bool {
    matches!(message, RigMessage::User { .. })
}

fn is_human_user_message(message: &RigMessage) -> bool {
    use rig_core::completion::message::UserContent;

    matches!(
        message,
        RigMessage::User { content }
            if content
                .iter()
                .all(|item| !matches!(item, UserContent::ToolResult(_)))
    )
}

fn repair_tool_protocol_history(history: &mut Vec<RigMessage>) {
    use rig_core::completion::message::{AssistantContent, UserContent};
    use std::collections::BTreeSet;

    fn assistant_tool_calls(message: &RigMessage) -> BTreeSet<String> {
        let RigMessage::Assistant { content, .. } = message else {
            return BTreeSet::new();
        };
        content
            .iter()
            .filter_map(|item| match item {
                AssistantContent::ToolCall(call) => {
                    Some(call.call_id.as_ref().unwrap_or(&call.id).clone())
                }
                _ => None,
            })
            .collect()
    }

    fn tool_results(message: &RigMessage) -> Option<BTreeSet<String>> {
        let RigMessage::User { content } = message else {
            return None;
        };
        let results = content
            .iter()
            .filter_map(|item| match item {
                UserContent::ToolResult(result) => {
                    Some(result.call_id.as_ref().unwrap_or(&result.id).clone())
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        (!results.is_empty()).then_some(results)
    }

    let original = std::mem::take(history);
    let mut repaired = Vec::with_capacity(original.len());
    let mut index = 0;
    while index < original.len() {
        let expected = assistant_tool_calls(&original[index]);
        if expected.is_empty() {
            if tool_results(&original[index]).is_none() {
                repaired.push(original[index].clone());
            }
            index += 1;
            continue;
        }

        let group_start = index;
        index += 1;
        let mut answered = BTreeSet::new();
        while index < original.len() {
            let Some(results) = tool_results(&original[index]) else {
                break;
            };
            answered.extend(results);
            index += 1;
        }
        if answered == expected {
            repaired.extend(original[group_start..index].iter().cloned());
        }
    }
    *history = repaired;
}

/// Replace the request-only augmented prompt returned by the provider with
/// the canonical user message. Providers are expected to return the turn
/// prompt at the prior-history boundary. If a provider omits it, insert the
/// canonical prompt at that boundary so history still records the user turn.
pub(crate) fn restore_canonical_turn_prompt(
    history: &mut Vec<RigMessage>,
    prior_history_len: usize,
    canonical_prompt: RigMessage,
) {
    if history.get(prior_history_len).is_some_and(is_user_message) {
        history[prior_history_len] = canonical_prompt;
    } else if prior_history_len <= history.len() {
        history.insert(prior_history_len, canonical_prompt);
    } else {
        history.push(canonical_prompt);
    }
}

pub(crate) fn local_compact_summary(messages: &[RigMessage]) -> String {
    let mut lines = vec![format!(
        "Local compact summary of {} earlier message(s):",
        messages.len()
    )];
    for message in messages.iter().take(12) {
        let role = match message {
            RigMessage::User { .. } => "User",
            RigMessage::Assistant { .. } => "Assistant",
            RigMessage::System { .. } => "System",
        };
        lines.push(format!(
            "- {role}: {}",
            truncate_compact_text(&message_text_estimate(message), 200)
        ));
    }
    if messages.len() > 12 {
        lines.push(format!(
            "- ... {} additional compacted message(s)",
            messages.len() - 12
        ));
    }
    lines.join("\n")
}

fn truncate_compact_text(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out = value.chars().take(max_chars).collect::<String>();
    out.push_str("...");
    out
}

/// Rough token estimate: ~4 characters per token for English text. This is a
/// heuristic, not an exact tokenizer count, but good enough for context-window
/// management when a real tokenizer isn't available.
fn estimate_tokens(text: &str) -> usize {
    // ceil division by 4
    text.len().div_ceil(4)
}

/// Extract a best-effort text representation from a rig message for token
/// estimation. Covers user text, assistant text, tool calls, and tool results.
fn message_text_estimate(msg: &RigMessage) -> String {
    use rig_core::completion::message::{AssistantContent, ToolResultContent, UserContent};
    use rig_core::completion::Message;

    match msg {
        Message::User { content } => {
            let mut parts = Vec::new();
            for item in content.iter() {
                match item {
                    UserContent::Text(t) => parts.push(t.text.clone()),
                    UserContent::ToolResult(tr) => {
                        for c in tr.content.iter() {
                            if let ToolResultContent::Text(t) = c {
                                parts.push(t.text.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            parts.join(" ")
        }
        Message::Assistant { content, .. } => {
            let mut parts = Vec::new();
            for item in content.iter() {
                match item {
                    AssistantContent::Text(t) => parts.push(t.text.clone()),
                    AssistantContent::ToolCall(tc) => {
                        parts.push(tc.function.name.clone());
                        parts.push(tc.function.arguments.to_string());
                    }
                    _ => {}
                }
            }
            parts.join(" ")
        }
        Message::System { content } => content.clone(),
    }
}

/// Total estimated tokens across all messages in the history.
fn total_estimated_tokens(history: &[RigMessage]) -> usize {
    history
        .iter()
        .map(|msg| estimate_tokens(&message_text_estimate(msg)))
        .sum()
}

/// Drop messages from the front until the estimated token count is at or below
/// `max_tokens`. Always keeps the most recent message so the conversation
/// doesn't become empty. After dropping, also removes orphan tool-result
/// leaders (same invariant as `trim_history`).
fn trim_history_by_tokens(history: &mut Vec<RigMessage>, max_tokens: usize) {
    if history.len() <= 1 {
        return;
    }
    while total_estimated_tokens(history) > max_tokens && history.len() > 1 {
        history.remove(0);
    }
    while history.first().is_some_and(is_orphan_tool_result) {
        history.remove(0);
    }
}

pub(crate) fn compact_history_with_policy(
    history: &mut Vec<RigMessage>,
    max_messages: usize,
    max_tokens: Option<usize>,
) -> Vec<RigMessage> {
    let before = history.clone();
    trim_history(history, max_messages.max(1));
    if let Some(max_tokens) = max_tokens {
        trim_history_by_tokens(history, max_tokens.max(1));
    }
    let dropped = before.len().saturating_sub(history.len());
    before.into_iter().take(dropped).collect()
}

/// Use the LLM (via `TaskType::General`) to produce a concise summary of
/// dropped conversation messages. If `existing_summary` is present, the LLM
/// is asked to update it rather than start from scratch. Returns the summary
/// text on success, or an error if the LLM call fails.
async fn summarize_dropped_messages(
    router: &Arc<dyn crate::llm::router::LlmRouterTrait>,
    dropped_text: &str,
    existing_summary: Option<&str>,
) -> anyhow::Result<String> {
    use crate::llm::types::{ChatMessage, ChatRequest, TaskType};

    let system_prompt = match existing_summary {
        Some(prev) if !prev.is_empty() => format!(
            "You are a conversation memory manager. Your job is to update the \
             existing conversation summary with new information from the messages \
             that were just condensed from the context window.\n\n\
             EXISTING SUMMARY:\n{prev}\n\n\
             Produce an updated summary that preserves important information from \
             both the existing summary and the new messages. Focus on: key facts, \
             decisions made, action items, user preferences, and unresolved \
             questions. Keep it concise (under 300 words) and well-organized. \
             Output only the updated summary, no preamble."
        ),
        _ => "You are a conversation summarizer. Given the following dialogue \
             excerpt (messages that were condensed from the context window), \
             produce a concise summary that captures the key information, \
             decisions, user preferences, and action items. Focus on what would \
             be useful to remember for continuing the conversation later. \
             Keep it under 300 words. Output only the summary, no preamble."
            .to_string(),
    };

    let request = ChatRequest {
        messages: vec![ChatMessage::User(format!(
            "Messages to summarize:\n---\n{dropped_text}\n---"
        ))],
        task_type: TaskType::General,
        system_prompt: Some(system_prompt),
        max_tokens: Some(500),
        temperature: Some(0.3),
        tools: Vec::new(),
        reasoning_effort: None,
    };

    let response = router.chat(request).await?;
    Ok(response.content.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::types::TokenUsage;
    use crate::features::FeatureSnapshot;
    use crate::llm::providers::agent_loop::AgentRunOutput;
    use crate::llm::types::{AssistantMessage, ChatRequest, StopReason};
    use crate::tools::registry::ToolRegistry;
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;

    /// Mock router that scripts the events `run_agent` emits and the messages
    /// this turn produces.
    struct MockRouter {
        events: StdMutex<Vec<AgentEvent>>,
        turn_messages: Vec<RigMessage>,
        observed_prompts: Option<Arc<StdMutex<Vec<RigMessage>>>>,
        fail: bool,
        stop_reason: StopReason,
    }

    impl MockRouter {
        fn new(events: Vec<AgentEvent>, turn_messages: Vec<ChatMessage>) -> Self {
            Self {
                events: StdMutex::new(events),
                turn_messages: turn_messages
                    .iter()
                    .map(|m| chat_message_to_rig(m).unwrap())
                    .collect(),
                observed_prompts: None,
                fail: false,
                stop_reason: StopReason::Stop,
            }
        }

        fn capturing(
            observed_prompts: Arc<StdMutex<Vec<RigMessage>>>,
            turn_messages: Vec<ChatMessage>,
        ) -> Self {
            Self {
                events: StdMutex::new(Vec::new()),
                turn_messages: turn_messages
                    .iter()
                    .map(|m| chat_message_to_rig(m).unwrap())
                    .collect(),
                observed_prompts: Some(observed_prompts),
                fail: false,
                stop_reason: StopReason::Stop,
            }
        }

        fn failing() -> Self {
            Self {
                events: StdMutex::new(Vec::new()),
                turn_messages: Vec::new(),
                observed_prompts: None,
                fail: true,
                stop_reason: StopReason::Stop,
            }
        }
    }

    #[async_trait]
    impl LlmRouterTrait for MockRouter {
        async fn chat(&self, _request: ChatRequest) -> anyhow::Result<AssistantMessage> {
            unimplemented!("MockRouter only implements run_agent")
        }

        async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
            if params.aborted.load(Ordering::SeqCst) {
                anyhow::bail!("aborted by caller");
            }
            if self.fail {
                anyhow::bail!("router boom");
            }
            if let Some(observed) = &self.observed_prompts {
                observed.lock().unwrap().push(params.prompt.clone());
            }
            for event in self.events.lock().unwrap().drain(..) {
                let _ = params.events.send(event);
            }
            let mut history = params.history;
            history.extend(self.turn_messages.iter().cloned());
            Ok(AgentRunOutput {
                history,
                stop_reason: self.stop_reason.clone(),
                usage: TokenUsage::default(),
                compaction_summary: None,
                canonical_prompt_applied: false,
            })
        }
    }

    fn empty_registry() -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::new())
    }

    fn drain_events(rx: &mut broadcast::Receiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        events
    }

    #[tokio::test]
    async fn live_quality_exhausted_tool_loop_is_not_reported_as_completed() {
        for reason in [
            StopReason::ToolCalls,
            StopReason::IterationLimit,
            StopReason::TokenBudget,
            StopReason::Deadline,
        ] {
            let mut router = MockRouter::new(
                vec![],
                vec![
                    ChatMessage::User("finish the research".into()),
                    ChatMessage::Tool {
                        tool_call_id: "already-run".into(),
                        content: "durable tool result".into(),
                    },
                ],
            );
            router.stop_reason = reason.clone();
            let agent = Agent::new(Arc::new(router), empty_registry(), AgentConfig::default());
            let mut events = agent.subscribe();
            let result = agent.prompt("finish the research").await;
            assert!(
                result.is_err(),
                "an unfinished turn cannot claim success after {reason}"
            );
            let events = drain_events(&mut events);
            assert!(events.iter().any(|event| matches!(event, AgentEvent::Error { message } if message.contains("before a final answer"))));
            assert!(!events
                .iter()
                .any(|event| matches!(event, AgentEvent::Done { .. })));
            assert!(agent
                .messages()
                .await
                .iter()
                .any(|message| message.text_for_storage().contains("durable tool result")));
        }
    }

    #[tokio::test]
    async fn prompt_forwards_text_and_emits_done() {
        let router = Arc::new(MockRouter::new(
            vec![AgentEvent::TextDelta {
                delta: "Hello world".into(),
            }],
            vec![
                ChatMessage::User("hi".into()),
                ChatMessage::Assistant("Hello world".into()),
            ],
        ));
        let agent = Agent::new(
            router,
            empty_registry(),
            AgentConfig {
                system_prompt: "You are a helper.".into(),
                ..Default::default()
            },
        );
        let mut rx = agent.subscribe();

        agent.prompt("hi").await.unwrap();

        let events = drain_events(&mut rx);
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "Hello world")));
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::Done { stop_reason, .. } if *stop_reason == StopReason::Stop)));
    }

    #[tokio::test]
    async fn messages_prepends_system_and_reflects_returned_history() {
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![
                ChatMessage::User("hello".into()),
                ChatMessage::Assistant("Hi!".into()),
            ],
        ));
        let agent = Agent::new(
            router,
            empty_registry(),
            AgentConfig {
                system_prompt: "system".into(),
                ..Default::default()
            },
        );
        agent.prompt("hello").await.unwrap();

        let msgs = agent.messages().await;
        assert!(matches!(&msgs[0], ChatMessage::System(s) if s == "system"));
        assert!(matches!(&msgs[1], ChatMessage::User(u) if u == "hello"));
        assert!(matches!(&msgs[2], ChatMessage::Assistant(a) if a == "Hi!"));
    }

    #[tokio::test]
    async fn ephemeral_context_reaches_model_but_not_history_or_compaction() {
        let observed = Arc::new(StdMutex::new(Vec::new()));
        let augmented_parts = vec![
            ChatContentPart::text("Context:\n- Current time: EPHEMERAL_TIME"),
            ChatContentPart::text("<memories>EPHEMERAL_MEMORY</memories>"),
            ChatContentPart::text("canonical user request"),
        ];
        let router = Arc::new(MockRouter::capturing(
            observed.clone(),
            vec![
                ChatMessage::UserParts(augmented_parts),
                ChatMessage::Assistant("canonical answer".into()),
            ],
        ));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());

        agent
            .prompt_parts_with_ephemeral_context(
                vec![ChatContentPart::text("canonical user request")],
                vec![
                    ChatContentPart::text("Context:\n- Current time: EPHEMERAL_TIME"),
                    ChatContentPart::text("<memories>EPHEMERAL_MEMORY</memories>"),
                ],
                RunContext::chat("ephemeral-test", &FeatureSnapshot::default()),
            )
            .await
            .unwrap();

        let model_prompt = message_text_estimate(&observed.lock().unwrap()[0]);
        assert!(model_prompt.contains("EPHEMERAL_TIME"));
        assert!(model_prompt.contains("EPHEMERAL_MEMORY"));
        assert!(model_prompt.contains("canonical user request"));

        let stored_text = agent
            .messages()
            .await
            .iter()
            .map(ChatMessage::text_for_storage)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(stored_text.contains("canonical user request"));
        assert!(!stored_text.contains("EPHEMERAL_TIME"));
        assert!(!stored_text.contains("EPHEMERAL_MEMORY"));

        assert_eq!(agent.compact_history(1).await, 1);
        let summary = agent
            .conversation_summary
            .read()
            .await
            .clone()
            .unwrap_or_default();
        assert!(summary.contains("canonical user request"));
        assert!(!summary.contains("EPHEMERAL_TIME"));
        assert!(!summary.contains("EPHEMERAL_MEMORY"));
    }

    #[tokio::test]
    async fn tool_events_emitted_by_loop_reach_subscribers() {
        let router = Arc::new(MockRouter::new(
            vec![
                AgentEvent::ToolStart {
                    tool_name: "echo".into(),
                    tool_call_id: "tc_1".into(),
                    arguments: serde_json::json!({"text": "ping"}),
                    effect_contract: crate::tools::types::ToolEffectContract::pure(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                },
                AgentEvent::ToolEnd {
                    tool_name: "echo".into(),
                    tool_call_id: "tc_1".into(),
                    result: "ping".into(),
                    success: true,
                    outcome: crate::tools::types::ToolOutcome::Succeeded,
                    error: None,
                },
            ],
            vec![ChatMessage::Assistant("done".into())],
        ));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        let mut rx = agent.subscribe();

        agent.prompt("use a tool").await.unwrap();

        let events = drain_events(&mut rx);
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "echo")));
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, .. } if tool_name == "echo")));
    }

    #[tokio::test]
    async fn reasoning_events_reach_subscribers() {
        let router = Arc::new(MockRouter::new(
            vec![AgentEvent::Reasoning {
                delta: "thinking".into(),
            }],
            vec![],
        ));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        let mut rx = agent.subscribe();
        agent.prompt("x").await.unwrap();

        let events = drain_events(&mut rx);
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::Reasoning { delta } if delta == "thinking")));
    }

    #[tokio::test]
    async fn turn_event_channels_are_isolated() {
        let router = Arc::new(MockRouter::new(
            vec![AgentEvent::TextDelta {
                delta: "first turn only".into(),
            }],
            vec![ChatMessage::Assistant("done".into())],
        ));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        let first = agent.new_turn();
        let second = agent.new_turn();
        let mut first_rx = first.subscribe();
        let mut second_rx = second.subscribe();

        agent
            .prompt_parts_with_separate_model_input_for_turn(
                vec![ChatContentPart::text("first")],
                vec![ChatContentPart::text("first")],
                Vec::new(),
                RunContext::chat("turn-isolation", &FeatureSnapshot::default()),
                &first,
            )
            .await
            .unwrap();

        assert!(drain_events(&mut first_rx).iter().any(
            |event| matches!(event, AgentEvent::TextDelta { delta } if delta == "first turn only")
        ));
        assert!(matches!(
            second_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn durable_turn_preserves_the_prepared_cancellation_events_and_context() {
        use crate::runtime::context::ContextCoordinator;
        use crate::runtime::conversation::ConversationTurnRecord;
        use crate::runtime::run::RunKind;
        use crate::runtime::store::RuntimeStore;

        struct DurableRouter {
            turn: AgentTurn,
            context: Arc<crate::runtime::context::ContextTurn>,
        }

        #[async_trait]
        impl LlmRouterTrait for DurableRouter {
            async fn chat(&self, _: ChatRequest) -> anyhow::Result<AssistantMessage> {
                unreachable!("this test never summarizes")
            }

            async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
                assert!(Arc::ptr_eq(&params.aborted, &self.turn.aborted));
                assert!(Arc::ptr_eq(params.context.as_ref().unwrap(), &self.context));
                assert_eq!(
                    params.run_context.as_ref().unwrap().run_id,
                    self.context.run.run_id
                );
                let model_text = message_text_estimate(&params.prompt);
                assert!(model_text.contains("EPHEMERAL_CONTEXT"));
                assert!(model_text.contains("canonical request"));
                for event in [
                    AgentEvent::TurnStart { turn: 1 },
                    AgentEvent::TextDelta {
                        delta: "saved answer".into(),
                    },
                ] {
                    self.context.emit(event.clone()).await?;
                    let _ = params.events.send(event);
                }
                let answer = RigMessage::assistant("saved answer");
                self.context.finish_model(&answer).await?;
                let mut history = params.history;
                history.extend([params.prompt, answer]);
                Ok(AgentRunOutput {
                    history,
                    stop_reason: StopReason::Stop,
                    usage: TokenUsage::default(),
                    compaction_summary: None,
                    canonical_prompt_applied: false,
                })
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let database = Arc::new(
            mmdb::native_memory::MemoryDatabase::create_context(temp.path().join("context"))
                .unwrap(),
        );
        let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let coordinator = ContextCoordinator::new(database, runtime).unwrap();
        let features = FeatureSnapshot::default();
        let run = RunContext::chat("durable-prepared-turn", &features);
        let canonical = vec![ChatContentPart::text("canonical request")];
        let context = coordinator
            .begin_turn(
                run.clone(),
                canonical.clone(),
                ConversationTurnRecord::new(
                    &run.thread_id,
                    &run.run_id,
                    RunKind::Chat,
                    "canonical request",
                ),
                None,
            )
            .await
            .unwrap();
        let prepared = AgentTurn::new();
        let mut request_events = prepared.subscribe();
        let agent = Agent::new(
            Arc::new(DurableRouter {
                turn: prepared.clone(),
                context: context.clone(),
            }),
            empty_registry(),
            AgentConfig::default(),
        );
        let mut global_events = agent.subscribe();
        agent
            .prompt_parts_durable_with_turn(
                &prepared,
                canonical.clone(),
                canonical,
                vec![ChatContentPart::text("EPHEMERAL_CONTEXT")],
                run,
                context.clone(),
            )
            .await
            .unwrap();
        let events = drain_events(&mut request_events);
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::TextDelta { delta } if delta == "saved answer")
        ));
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::Done { .. })));
        assert!(drain_events(&mut global_events).is_empty());
        let stored = agent
            .messages()
            .await
            .iter()
            .map(ChatMessage::text_for_storage)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(stored.contains("canonical request"));
        assert!(!stored.contains("EPHEMERAL_CONTEXT"));
        assert!(context.projected_turn().await.1.is_some());
    }

    #[tokio::test]
    async fn pre_cancelled_turn_stays_cancelled_and_installs_canonical_prompt() {
        let router = Arc::new(MockRouter::new(vec![], vec![]));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        let turn = agent.new_turn();
        turn.abort();

        let error = agent
            .prompt_parts_with_separate_model_input_for_turn(
                vec![ChatContentPart::text("keep this cancelled request")],
                vec![ChatContentPart::text("augmented request")],
                Vec::new(),
                RunContext::chat("pre-cancelled", &FeatureSnapshot::default()),
                &turn,
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("aborted"));
        assert!(turn.is_aborted());
        let stored = agent
            .messages()
            .await
            .iter()
            .map(ChatMessage::text_for_storage)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(stored.contains("keep this cancelled request"));
        assert!(!stored.contains("augmented request"));
    }

    #[test]
    fn abort_sets_flag_immediately() {
        let router = Arc::new(MockRouter::new(vec![], vec![]));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        assert!(!agent.aborted.load(Ordering::SeqCst));
        agent.abort();
        assert!(agent.aborted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn router_error_emits_error_event_and_returns_err() {
        let router = Arc::new(MockRouter::failing());
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        let mut rx = agent.subscribe();

        let result = agent.prompt("x").await;
        assert!(result.is_err());

        let events = drain_events(&mut rx);
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::Error { message } if message.contains("boom"))));
    }

    #[tokio::test]
    async fn reset_history_clears() {
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![
                ChatMessage::User("a".into()),
                ChatMessage::Assistant("b".into()),
            ],
        ));
        let agent = Agent::new(
            router,
            empty_registry(),
            AgentConfig {
                system_prompt: "sys".into(),
                ..Default::default()
            },
        );
        agent.prompt("a").await.unwrap();
        assert!(agent.messages().await.len() > 1);

        agent.reset_history().await;
        let msgs = agent.messages().await;
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], ChatMessage::System(_)));
    }

    #[tokio::test]
    async fn empty_system_prompt_no_system_message() {
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![ChatMessage::Assistant("ok".into())],
        ));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        agent.prompt("hi").await.unwrap();

        let msgs = agent.messages().await;
        assert!(msgs
            .first()
            .is_none_or(|m| !matches!(m, ChatMessage::System(_))));
    }

    #[tokio::test]
    async fn tool_definitions_empty_for_fresh_registry() {
        let router = Arc::new(MockRouter::new(vec![], vec![]));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        let tools = agent.tool_definitions();
        assert!(tools.is_empty());
    }

    #[tokio::test]
    async fn history_accumulates_across_turns() {
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![
                ChatMessage::User("u".into()),
                ChatMessage::Assistant("a".into()),
            ],
        ));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());

        agent.prompt("t1").await.unwrap();
        let after_one = agent.messages().await.len();
        agent.prompt("t2").await.unwrap();
        let after_two = agent.messages().await.len();

        assert!(
            after_two > after_one,
            "history should accumulate across turns: {after_one} then {after_two}"
        );
    }

    #[tokio::test]
    async fn remove_last_user_turn_truncates_history_tail() {
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![
                ChatMessage::User("u".into()),
                ChatMessage::Assistant("a".into()),
            ],
        ));
        let agent = Agent::new(
            router,
            empty_registry(),
            AgentConfig {
                system_prompt: "sys".into(),
                ..Default::default()
            },
        );

        agent.prompt("t1").await.unwrap();
        assert!(agent.remove_last_user_turn().await);

        let messages = agent.messages().await;
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0], ChatMessage::System(system) if system == "sys"));
    }

    #[tokio::test]
    async fn remove_last_user_turn_does_not_leave_an_unanswered_tool_call() {
        use rig_core::completion::message::{
            ToolCall, ToolFunction, ToolResult, ToolResultContent,
        };
        use rig_core::OneOrMany;

        let router = Arc::new(MockRouter::new(vec![], vec![]));
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        *agent.history.write().await = vec![
            RigMessage::user("inspect the workspace"),
            RigMessage::from(
                ToolCall::new(
                    "tool-id".to_string(),
                    ToolFunction {
                        name: "read".to_string(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                    },
                )
                .with_call_id("call-id".to_string()),
            ),
            RigMessage::from(ToolResult {
                id: "tool-id".to_string(),
                call_id: Some("call-id".to_string()),
                content: OneOrMany::one(ToolResultContent::text("contents")),
            }),
            RigMessage::assistant("done"),
        ];

        assert!(agent.remove_last_user_turn().await);
        assert!(
            agent.history.read().await.is_empty(),
            "undo must remove the complete user/tool exchange"
        );
    }

    #[test]
    fn malformed_tool_history_is_repaired_before_reuse() {
        use rig_core::completion::message::{ToolCall, ToolFunction};

        let mut history = vec![
            RigMessage::user("inspect the workspace"),
            RigMessage::from(
                ToolCall::new(
                    "tool-id".to_string(),
                    ToolFunction {
                        name: "read".to_string(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                    },
                )
                .with_call_id("call-id".to_string()),
            ),
            RigMessage::user("continue"),
        ];

        repair_tool_protocol_history(&mut history);

        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|message| {
            !matches!(
                message,
                RigMessage::Assistant { content, .. }
                    if content.iter().any(|item| matches!(
                        item,
                        rig_core::completion::message::AssistantContent::ToolCall(_)
                    ))
            )
        }));
    }

    #[tokio::test]
    async fn compact_history_keeps_recent_messages() {
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![
                ChatMessage::User("u".into()),
                ChatMessage::Assistant("a".into()),
            ],
        ));
        let agent = Agent::new(
            router,
            empty_registry(),
            AgentConfig {
                system_prompt: "sys".into(),
                ..Default::default()
            },
        );

        agent.prompt("t1").await.unwrap();
        agent.prompt("t2").await.unwrap();
        agent.prompt("t3").await.unwrap();

        let removed = agent.compact_history(2).await;
        assert_eq!(removed, 4);

        let messages = agent.messages().await;
        assert_eq!(messages.len(), 3);
        assert!(matches!(&messages[0], ChatMessage::System(system) if system == "sys"));
        assert_eq!(agent.compact_history(10).await, 0);
    }

    #[test]
    fn trim_history_drops_oldest_and_avoids_orphan_tool_result() {
        let mut history: Vec<RigMessage> = (0..MAX_CONTEXT_MESSAGES + 5)
            .map(|i| RigMessage::user(format!("m{i}")))
            .collect();
        trim_history(&mut history, MAX_CONTEXT_MESSAGES);
        assert!(history.len() <= MAX_CONTEXT_MESSAGES);
    }

    #[test]
    fn estimate_tokens_ceil_division() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("12345678"), 2);
    }

    #[test]
    fn total_estimated_tokens_sums_messages() {
        let history = vec![
            RigMessage::user("hello world"),
            RigMessage::assistant("hi there"),
        ];
        let total = total_estimated_tokens(&history);
        // "hello world" = 11 chars → 3 tokens, "hi there" = 8 chars → 2 tokens
        assert_eq!(total, 5);
    }

    #[test]
    fn trim_history_by_tokens_drops_oldest() {
        let mut history = vec![
            RigMessage::user("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), // ~52 chars
            RigMessage::user("bbbb"),                                                 // 4 chars
            RigMessage::user("cccc"),                                                 // 4 chars
        ];
        // Total: ~60 chars = ~15 tokens. Limit to 5 tokens → drop oldest.
        trim_history_by_tokens(&mut history, 5);
        assert!(total_estimated_tokens(&history) <= 5);
        // Should have kept the most recent messages
        assert!(!history.is_empty());
        // The first message should be gone (it had the most tokens)
        let first_text = message_text_estimate(&history[0]);
        assert!(!first_text.contains("aaaa"));
    }

    #[test]
    fn trim_history_by_tokens_keeps_at_least_one() {
        let mut history = vec![RigMessage::user(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )];
        trim_history_by_tokens(&mut history, 1);
        assert_eq!(history.len(), 1); // never empties history entirely
    }
}
