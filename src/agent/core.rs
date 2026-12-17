//! Agent wrapper around the persisted model/tool loop.
//!
//! `Agent` keeps miumiu's public contract — `subscribe()` broadcast of
//! `AgentEvent`, `prompt`/`prompt_turn`, `messages`, `reset_history`,
//! `tool_definitions` — and delegates the model→tool-call→result loop to
//! `LlmRouterTrait::run_agent`. The driver awaits durable context boundaries
//! while native provider clients own wire formats and streaming aggregation.
//!
//! Canonical conversation history uses `ModelMessage` so the loop
//! round-trips losslessly across turns; we convert to `ChatMessage` only at
//! the `messages()` persistence boundary. The system prompt lives in
//! `AgentConfig` and is passed to providers as system instructions (not stored
//! in history).
//!
//! Tool execution flows through `tools::dispatch::dispatch_tool_call`, which
//! delegates to a feature-scoped `ToolRegistry` snapshot.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use miumiu_contracts::model::{AssistantContent, ModelMessage};
use tokio::sync::{broadcast, RwLock};

use crate::agent::types::{AgentConfig, AgentEvent, AgentTool};
use crate::llm::providers::agent_loop::{AgentRunControl, AgentRunParams};
use crate::llm::router::LlmRouterTrait;
use crate::llm::types::{ChatContentPart, ChatMessage};
use crate::runtime::run::RunContext;
use crate::tools::dispatch::list_tool_definitions;
use crate::tools::registry::ToolRegistry;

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

#[derive(Default)]
pub struct TurnInput<'a> {
    pub canonical_parts: Vec<ChatContentPart>,
    pub model_parts: Option<Vec<ChatContentPart>>,
    pub ephemeral_prefixes: Vec<ChatContentPart>,
    pub run_context: Option<RunContext>,
    pub context: Option<Arc<crate::runtime::context::ContextTurn>>,
    pub turn: Option<&'a AgentTurn>,
}

pub struct Agent {
    history: Arc<RwLock<Vec<ModelMessage>>>,
    router: Arc<dyn LlmRouterTrait>,
    registry: Arc<ToolRegistry>,
    config: AgentConfig,
    event_sender: broadcast::Sender<AgentEvent>,
    conversation_summary: Arc<RwLock<Option<String>>>,
}

impl Agent {
    pub fn new(
        router: Arc<dyn LlmRouterTrait>,
        registry: Arc<ToolRegistry>,
        config: AgentConfig,
    ) -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self {
            history: Arc::new(RwLock::new(Vec::new())),
            router,
            registry,
            config,
            event_sender: tx,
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
        crate::harness::drivers::checkout::snapshot(
            path,
            revision,
            self.config.feature_scope,
            &self.config.feature_snapshot,
        )
        .await
    }

    fn workspace_sandbox(&self, root: std::path::PathBuf) -> anyhow::Result<Arc<crate::tools::sandbox::Sandbox>> {
        let limits = crate::tools::sandbox::SandboxLimits::default();
        match &self.config.workspace_policy {
            Some(policy) => policy.rebind(root, limits),
            None => crate::tools::sandbox::Sandbox::new(root, limits),
        }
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
        let sandbox = self.workspace_sandbox(root.into())?;
        let registry = ToolRegistry::new();
        let mut registrations = Vec::new();
        for tool in crate::tools::implementations::file_tools::file_tools(sandbox) {
            if !read_only || tool.feature.as_str() == crate::features::WORKSPACE_READ {
                registrations.push(registry.register_scoped(self.config.feature_scope, tool)?);
            }
        }
        let snapshot = registry.snapshot(self.config.feature_scope, &self.config.feature_snapshot);
        anyhow::ensure!(
            !snapshot.list_tools().is_empty(),
            "workspace reading is not enabled for this profile"
        );
        Ok(snapshot)
    }

    /// Freezes a per-turn tool snapshot rebound to `workspace` for enabled
    /// workspace/shell tools without mutating the shared `ToolRegistry`.
    pub(crate) fn workspace_tools_snapshot(
        &self,
        workspace: &std::path::Path,
        user_turn: Option<&crate::runtime::context::UserTurnHandle>,
    ) -> anyhow::Result<crate::tools::registry::ToolSetSnapshot> {
        let mut snapshot = match user_turn {
            Some(handle) => self.registry.snapshot_for_user(
                self.config.feature_scope,
                &self.config.feature_snapshot,
                Some(handle),
            ),
            None => self
                .registry
                .snapshot(self.config.feature_scope, &self.config.feature_snapshot),
        };
        let sandbox = self.workspace_sandbox(workspace.to_path_buf())?;
        for tool in crate::tools::implementations::file_tools::file_tools(sandbox.clone()) {
            snapshot.replace_if_present(tool);
        }
        #[cfg(feature = "feature-shell")]
        snapshot.replace_if_present(crate::tools::implementations::shell_tools::shell_tool(
            sandbox,
        ));
        Ok(snapshot)
    }

    pub fn new_turn(&self) -> AgentTurn {
        AgentTurn::new()
    }

    /// Run one conversational turn through the persisted model/tool driver,
    /// forwarding streamed events and retaining the resulting working window.
    pub async fn prompt(&self, user_input: &str) -> anyhow::Result<()> {
        self.prompt_turn(TurnInput {
            canonical_parts: vec![ChatContentPart::text(user_input)],
            ..Default::default()
        })
        .await
    }

    pub async fn restore_model_window(&self, messages: Vec<ModelMessage>) {
        *self.history.write().await = messages;
        *self.conversation_summary.write().await = None;
    }

    pub async fn prompt_turn(&self, input: TurnInput<'_>) -> anyhow::Result<()> {
        let owned_turn;
        let turn = match input.turn {
            Some(turn) => turn,
            None => {
                owned_turn = AgentTurn {
                    terminal: None,
                    event_sender: self.event_sender.clone(),
                    aborted: Arc::new(AtomicBool::new(false)),
                };
                &owned_turn
            }
        };
        let run_context = input.run_context;
        let context = input.context;
        let mut model_parts = input.ephemeral_prefixes;
        model_parts.extend(
            input
                .model_parts
                .unwrap_or_else(|| input.canonical_parts.clone()),
        );
        let model_user_message = ChatMessage::UserParts(model_parts);
        let canonical_user_message = ChatMessage::UserParts(input.canonical_parts);

        match (&self.config.execution, &run_context) {
            (Some(execution), Some(run)) => execution.validate_run(run)?,
            (None, run)
                if !run.as_ref().is_some_and(|r| {
                    r.work.is_some() || r.kind == crate::runtime::run::RunKind::Work
                }) => {}
            _ => anyhow::bail!("work execution requires its owning authority"),
        }
        let convert_msg = |msg: &ChatMessage| match ModelMessage::from_chat_message(msg) {
            Ok(message) => Ok(message),
            Err(error) => {
                let _ = turn.event_sender.send(AgentEvent::Error {
                    message: error.to_string(),
                });
                Err(error)
            }
        };
        let prompt = convert_msg(&model_user_message)?;
        let canonical_prompt = convert_msg(&canonical_user_message)?;

        let history = {
            let mut history = self.history.write().await;
            repair_tool_protocol_history(&mut history);
            history.clone()
        };
        let prior_history_len = history.len();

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
            (!prompt.is_empty()).then_some(prompt)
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
            aborted: turn.aborted.clone(),
            events: turn.event_sender.clone(),
            model_output_limit: 0,
            feature_scope: self.config.feature_scope,
            feature_snapshot: self.config.feature_snapshot.clone(),
            run_context,
            context: context.clone(),
            replay_guard: Arc::new(AtomicBool::new(false)),
            model_context_limit: 0,
            model_input_limit: None,
            model_id: String::new(),
            reasoning_effort: None,
            supports_reasoning: false,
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
                    let mut history = self.history.write().await;
                    *history = output.history;
                    if let Some(message) = history.iter_mut().rev().find(|message| {
                        serde_json::to_value(&**message).ok().as_ref() == Some(&model_prompt_value)
                    }) {
                        *message = canonical_prompt;
                    }
                    if context.is_none() {
                        trim_history(&mut history, MAX_CONTEXT_MESSAGES);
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

    pub async fn reset_history(&self) {
        self.history.write().await.clear();
        *self.conversation_summary.write().await = None;
    }

    /// Conversation history as `ChatMessage`s for persistence/display. Prepends
    /// the configured system prompt and converts canonical `ModelMessage` history.
    pub async fn messages(&self) -> Vec<ChatMessage> {
        let history = self.history.read().await;
        let mut out = Vec::new();
        if !self.config.system_prompt.is_empty() {
            out.push(ChatMessage::System(self.config.system_prompt.clone()));
        }
        out.extend(ModelMessage::to_chat_messages(&history));
        out
    }
}

/// Keep at most `max` history messages, dropping from the front. Then drop any
/// leading orphaned tool-result messages so the trimmed history never starts
/// with a tool result lacking its originating tool call.
fn trim_history(history: &mut Vec<ModelMessage>, max: usize) {
    if history.len() > max {
        let excess = history.len() - max;
        history.drain(0..excess);
    }
    while history
        .first()
        .is_some_and(ModelMessage::is_orphan_tool_result)
    {
        history.remove(0);
    }
}

fn is_user_message(message: &ModelMessage) -> bool {
    matches!(message, ModelMessage::User { .. })
}

fn repair_tool_protocol_history(history: &mut Vec<ModelMessage>) {
    use std::collections::BTreeSet;

    fn assistant_tool_calls(message: &ModelMessage) -> BTreeSet<String> {
        let ModelMessage::Assistant { content, .. } = message else {
            return BTreeSet::new();
        };
        content
            .iter()
            .filter_map(|item| match item {
                AssistantContent::ToolCall(call) => Some(call.correlation_id().to_owned()),
                _ => None,
            })
            .collect()
    }

    fn tool_results(message: &ModelMessage) -> Option<BTreeSet<String>> {
        let ModelMessage::User { content } = message else {
            return None;
        };
        let results = content
            .iter()
            .filter_map(|item| item.tool_result_correlation_id().map(str::to_owned))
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
    history: &mut Vec<ModelMessage>,
    prior_history_len: usize,
    canonical_prompt: ModelMessage,
) {
    if history.get(prior_history_len).is_some_and(is_user_message) {
        history[prior_history_len] = canonical_prompt;
    } else if prior_history_len <= history.len() {
        history.insert(prior_history_len, canonical_prompt);
    } else {
        history.push(canonical_prompt);
    }
}

pub(crate) fn local_compact_summary(messages: &[ModelMessage]) -> String {
    let mut lines = vec![format!(
        "Local compact summary of {} earlier message(s):",
        messages.len()
    )];
    for message in messages.iter().take(12) {
        let role = match message {
            ModelMessage::User { .. } => "User",
            ModelMessage::Assistant { .. } => "Assistant",
            ModelMessage::System { .. } => "System",
        };
        lines.push(format!(
            "- {role}: {}",
            truncate_compact_text(&message.text_estimate(), 200)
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

pub(crate) fn compact_history_with_policy(
    history: &mut Vec<ModelMessage>,
    max_messages: usize,
) -> Vec<ModelMessage> {
    let before = history.clone();
    trim_history(history, max_messages.max(1));
    let dropped = before.len().saturating_sub(history.len());
    before.into_iter().take(dropped).collect()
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

    struct MockRouter {
        events: StdMutex<Vec<AgentEvent>>,
        turn_messages: Vec<ModelMessage>,
        observed_prompts: Option<Arc<StdMutex<Vec<ModelMessage>>>>,
        fail: bool,
        stop_reason: StopReason,
    }

    impl MockRouter {
        fn new(events: Vec<AgentEvent>, turn_messages: Vec<ChatMessage>) -> Self {
            Self {
                events: StdMutex::new(events),
                turn_messages: turn_messages
                    .iter()
                    .map(|m| ModelMessage::from_chat_message(m).unwrap())
                    .collect(),
                observed_prompts: None,
                fail: false,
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
            })
        }
    }

    fn empty_registry() -> Arc<ToolRegistry> {
        Arc::new(ToolRegistry::new())
    }

    fn drain_events(rx: &mut broadcast::Receiver<AgentEvent>) -> Vec<AgentEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn exhausted_budgets_emit_error_and_preserve_history() {
        for reason in [StopReason::ToolCalls, StopReason::IterationLimit, StopReason::TokenBudget, StopReason::Deadline] {
            let mut router = MockRouter::new(vec![], vec![
                ChatMessage::User("finish".into()),
                ChatMessage::Tool { tool_call_id: "already-run".into(), content: "durable tool result".into() },
            ]);
            router.stop_reason = reason.clone();
            let agent = Agent::new(Arc::new(router), empty_registry(), AgentConfig::default());
            let mut events = agent.subscribe();
            assert!(agent.prompt("finish").await.is_err(), "{reason}");
            let ev = drain_events(&mut events);
            assert!(ev.iter().any(|e| matches!(e, AgentEvent::Error { message } if message.contains("before a final answer"))));
            assert!(!ev.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
            assert!(agent.messages().await.iter().any(|m| m.text_for_storage().contains("durable tool result")));
        }
    }

    #[tokio::test]
    async fn prompt_streams_accumulates_resets_and_propagates_errors() {
        let router = Arc::new(MockRouter::new(
            vec![
                AgentEvent::TextDelta { delta: "Hello".into() },
                AgentEvent::Reasoning { delta: "thinking".into() },
                AgentEvent::ToolStart {
                    tool_name: "echo".into(),
                    tool_call_id: "tc_1".into(),
                    arguments: serde_json::json!({}),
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
            vec![ChatMessage::User("hi".into()), ChatMessage::Assistant("Hello".into())],
        ));
        let agent = Agent::new(router, empty_registry(), AgentConfig { system_prompt: "sys".into(), ..Default::default() });
        let mut rx = agent.subscribe();
        agent.prompt("hi").await.unwrap();
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "Hello")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Reasoning { delta } if delta == "thinking")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, .. } if tool_name == "echo")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason, .. } if *stop_reason == StopReason::Stop)));

        let after_one = agent.messages().await;
        assert_eq!(after_one.len(), 3);
        agent.prompt("hi").await.unwrap();
        assert!(agent.messages().await.len() > after_one.len());

        agent.reset_history().await;
        assert_eq!(agent.messages().await.len(), 1);
        assert!(Agent::new(Arc::new(MockRouter { fail: true, ..MockRouter::new(vec![], vec![]) }), empty_registry(), AgentConfig::default()).prompt("x").await.is_err());
    }

    #[tokio::test]
    async fn ephemeral_context_reaches_model_but_not_history_or_compaction() {
        let observed = Arc::new(StdMutex::new(Vec::new()));
        let augmented = vec![
            ChatContentPart::text("Context:\n- Current time: EPHEMERAL_TIME"),
            ChatContentPart::text("canonical user request"),
        ];
        let router = Arc::new(MockRouter {
            observed_prompts: Some(observed.clone()),
            ..MockRouter::new(vec![], vec![ChatMessage::UserParts(augmented), ChatMessage::Assistant("canonical answer".into())])
        });
        let agent = Agent::new(router, empty_registry(), AgentConfig::default());
        agent.prompt_turn(TurnInput {
            canonical_parts: vec![ChatContentPart::text("canonical user request")],
            ephemeral_prefixes: vec![ChatContentPart::text("Context:\n- Current time: EPHEMERAL_TIME")],
            run_context: Some(RunContext::chat("ephemeral-test", &FeatureSnapshot::default())),
            ..Default::default()
        }).await.unwrap();

        let model_prompt = observed.lock().unwrap()[0].text_estimate();
        assert!(model_prompt.contains("EPHEMERAL_TIME") && model_prompt.contains("canonical user request"));
        let stored_text = agent.messages().await.iter().map(ChatMessage::text_for_storage).collect::<Vec<_>>().join("\n");
        assert!(stored_text.contains("canonical user request") && !stored_text.contains("EPHEMERAL_TIME"));

        let mut h = agent.history.write().await.clone();
        let summary = local_compact_summary(&compact_history_with_policy(&mut h, 1));
        assert!(summary.contains("canonical user request") && !summary.contains("EPHEMERAL_TIME"));
    }

    #[tokio::test]
    async fn turn_isolation_durable_context_and_pre_cancel() {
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
            async fn chat(&self, _: ChatRequest) -> anyhow::Result<AssistantMessage> { unimplemented!() }
            async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
                assert!(Arc::ptr_eq(&params.aborted, &self.turn.aborted));
                let model_text = params.prompt.text_estimate();
                assert!(model_text.contains("EPHEMERAL_CONTEXT") && model_text.contains("canonical request"));
                let ev = AgentEvent::TextDelta { delta: "saved answer".into() };
                self.context.emit(ev.clone()).await?;
                let _ = params.events.send(ev);
                let answer = ModelMessage::assistant("saved answer");
                self.context.finish_model(&answer).await?;
                let mut history = params.history;
                history.extend([params.prompt, answer]);
                Ok(AgentRunOutput { history, stop_reason: StopReason::Stop, usage: TokenUsage::default(), compaction_summary: None })
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let coordinator = ContextCoordinator::new(
            Arc::new(mmdb::Database::create(temp.path().join("context")).unwrap()),
            Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap()),
        ).unwrap();
        let run = RunContext::chat("durable-prepared-turn", &FeatureSnapshot::default());
        let canonical = vec![ChatContentPart::text("canonical request")];
        let context = coordinator.begin_turn(run.clone(), canonical.clone(), ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Chat, "canonical request"), None).await.unwrap();
        let prepared = AgentTurn::new();
        let mut request_events = prepared.subscribe();
        let agent = Agent::new(Arc::new(DurableRouter { turn: prepared.clone(), context: context.clone() }), empty_registry(), AgentConfig::default());
        let mut second_rx = agent.new_turn().subscribe();
        agent.prompt_turn(TurnInput {
            canonical_parts: canonical.clone(),
            model_parts: Some(canonical),
            ephemeral_prefixes: vec![ChatContentPart::text("EPHEMERAL_CONTEXT")],
            run_context: Some(run),
            context: Some(context.clone()),
            turn: Some(&prepared),
        }).await.unwrap();
        assert!(drain_events(&mut request_events).iter().any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "saved answer")));
        assert!(second_rx.try_recv().is_err());

        let pre_cancel_agent = Agent::new(Arc::new(MockRouter::new(vec![], vec![])), empty_registry(), AgentConfig::default());
        let turn = pre_cancel_agent.new_turn();
        turn.abort();
        assert!(pre_cancel_agent.prompt_turn(TurnInput {
            canonical_parts: vec![ChatContentPart::text("keep this cancelled request")],
            model_parts: Some(vec![ChatContentPart::text("augmented request")]),
            run_context: Some(RunContext::chat("pre-cancelled", &FeatureSnapshot::default())),
            turn: Some(&turn),
            ..Default::default()
        }).await.is_err());
        let stored = pre_cancel_agent.messages().await.iter().map(ChatMessage::text_for_storage).collect::<Vec<_>>().join("\n");
        assert!(stored.contains("keep this cancelled request") && !stored.contains("augmented request"));
    }

    #[test]
    fn history_repair_and_trim_drop_orphans() {
        use miumiu_contracts::model::ModelToolCall;
        let mut history = vec![
            ModelMessage::user("inspect"),
            ModelMessage::Assistant {
                id: None,
                content: vec![AssistantContent::ToolCall(
                    ModelToolCall::new("tool-id", "read", serde_json::json!({}))
                        .with_call_id("call-id"),
                )],
            },
            ModelMessage::user("continue"),
        ];
        repair_tool_protocol_history(&mut history);
        assert_eq!(history.len(), 2);

        let mut oversized: Vec<ModelMessage> = (0..MAX_CONTEXT_MESSAGES + 5)
            .map(|i| ModelMessage::user(format!("m{i}")))
            .collect();
        trim_history(&mut oversized, MAX_CONTEXT_MESSAGES);
        assert!(oversized.len() <= MAX_CONTEXT_MESSAGES);
    }
}
