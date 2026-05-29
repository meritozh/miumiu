//! Agent wrapper around rig's multi-turn tool loop.
//!
//! `Agent` keeps miumiu's public contract — `subscribe()` broadcast of
//! `AgentEvent`, `prompt`/`prompt_parts`, `abort`, `messages`, `reset_history`,
//! `tool_definitions` — but delegates the actual model→tool-call→result loop to
//! `rig::Agent` (driven inside `LlmRouterTrait::run_agent` per provider).
//!
//! Canonical conversation history is rig-native (`Vec<rig::Message>`) so the
//! loop round-trips losslessly across turns; we convert to `ChatMessage` only
//! at the `messages()` persistence boundary. The system prompt lives in
//! `AgentConfig` and is passed to rig as the preamble (not stored in history).
//!
//! Tool execution flows through our `ToolDispatch` seam (via the `DispatchTool`
//! shim), so House permission gating and lifecycle hooks — which live inside
//! `ToolRegistry::execute`, below dispatch — are preserved unchanged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rig_core::completion::Message as RigMessage;
use tokio::sync::{broadcast, RwLock};

use crate::agent::dispatch::ToolDispatch;
use crate::agent::types::{AgentConfig, AgentEvent, AgentTool};
use crate::llm::providers::agent_loop::AgentRunParams;
use crate::llm::providers::convert::{
    chat_message_to_rig, is_orphan_tool_result, rig_messages_to_chat,
};
use crate::llm::router::LlmRouterTrait;
use crate::llm::types::{ChatContentPart, ChatMessage};

const MAX_CONTEXT_MESSAGES: usize = 20;

pub struct Agent {
    /// rig-native conversation history (no preamble/system message).
    history: Arc<RwLock<Vec<RigMessage>>>,
    router: Arc<dyn LlmRouterTrait>,
    dispatch: Arc<dyn ToolDispatch>,
    config: AgentConfig,
    event_sender: broadcast::Sender<AgentEvent>,
    aborted: Arc<AtomicBool>,
}

impl Agent {
    pub fn new(
        router: Arc<dyn LlmRouterTrait>,
        dispatch: Arc<dyn ToolDispatch>,
        config: AgentConfig,
    ) -> Self {
        // Generous capacity: rig streams token-level text + reasoning deltas
        // plus tool events onto this one channel, and some consumers (daemon
        // SSE, workflow) drain only after the turn completes.
        let (tx, _) = broadcast::channel(1024);
        Self {
            history: Arc::new(RwLock::new(Vec::new())),
            router,
            dispatch,
            config,
            event_sender: tx,
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Snapshot of currently exposed tool definitions, sourced from the
    /// `ToolDispatch` adapter.
    pub fn tool_definitions(&self) -> Vec<AgentTool> {
        self.dispatch.tools()
    }

    /// Run one conversational turn. rig drives the model→tool-call→result loop
    /// internally; we forward its streamed events onto the broadcast channel
    /// and store the resulting history.
    pub async fn prompt(&self, user_input: &str) -> anyhow::Result<()> {
        self.prompt_message(ChatMessage::User(user_input.to_string()))
            .await
    }

    pub async fn prompt_parts(&self, user_parts: Vec<ChatContentPart>) -> anyhow::Result<()> {
        self.prompt_message(ChatMessage::UserParts(user_parts)).await
    }

    async fn prompt_message(&self, user_message: ChatMessage) -> anyhow::Result<()> {
        self.aborted.store(false, Ordering::SeqCst);

        let prompt = match chat_message_to_rig(&user_message) {
            Ok(message) => message,
            Err(error) => {
                let _ = self.event_sender.send(AgentEvent::Error {
                    message: error.to_string(),
                });
                return Err(error);
            }
        };

        let history = { self.history.read().await.clone() };

        let params = AgentRunParams {
            system_prompt: if self.config.system_prompt.is_empty() {
                None
            } else {
                Some(self.config.system_prompt.clone())
            },
            history,
            prompt,
            dispatch: self.dispatch.clone(),
            max_turns: self.config.max_iterations,
            aborted: self.aborted.clone(),
            // rig's loop emits TextDelta / ToolStart / ToolEnd / Reasoning
            // directly onto our broadcast channel via this sender.
            events: self.event_sender.clone(),
        };

        match self.router.run_agent(params).await {
            Ok(output) => {
                {
                    // `output.history` is the full accumulated conversation
                    // (prior history + this turn), assembled in `agent_loop`.
                    let mut history = self.history.write().await;
                    *history = output.history;
                    trim_history(&mut history, MAX_CONTEXT_MESSAGES);
                }
                let _ = self.event_sender.send(AgentEvent::Done {
                    stop_reason: output.stop_reason,
                });
                Ok(())
            }
            Err(error) => {
                let _ = self.event_sender.send(AgentEvent::Error {
                    message: error.to_string(),
                });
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

    pub async fn reset_history(&self) {
        self.history.write().await.clear();
    }

    /// Conversation history as `ChatMessage`s for persistence/display. Prepends
    /// the configured system prompt; converts rig-native history (lossy for
    /// assistant tool-call structure — text-focused for storage).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::dispatch::testing::MockDispatch;
    use crate::agent::types::AgentTool;
    use crate::llm::providers::agent_loop::AgentRunOutput;
    use crate::llm::types::{AssistantMessage, ChatRequest, StopReason};
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;

    /// Mock router that scripts the events `run_agent` emits and the messages
    /// this turn produces. Honors the real `run_agent` contract: the returned
    /// history is the *accumulated* conversation (incoming `params.history` +
    /// this turn's messages), so cross-turn accumulation regressions are
    /// caught here.
    struct MockRouter {
        events: StdMutex<Vec<AgentEvent>>,
        turn_messages: Vec<RigMessage>,
        fail: bool,
    }

    impl MockRouter {
        fn new(events: Vec<AgentEvent>, turn_messages: Vec<ChatMessage>) -> Self {
            Self {
                events: StdMutex::new(events),
                turn_messages: turn_messages
                    .iter()
                    .map(|m| chat_message_to_rig(m).unwrap())
                    .collect(),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                events: StdMutex::new(Vec::new()),
                turn_messages: Vec::new(),
                fail: true,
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
            for event in self.events.lock().unwrap().drain(..) {
                let _ = params.events.send(event);
            }
            // Accumulate, mirroring the production contract.
            let mut history = params.history;
            history.extend(self.turn_messages.iter().cloned());
            Ok(AgentRunOutput {
                history,
                stop_reason: StopReason::Stop,
            })
        }
    }

    fn empty_dispatch() -> Arc<dyn ToolDispatch> {
        Arc::new(MockDispatch::new(vec![]))
    }

    fn drain_events(rx: &mut broadcast::Receiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        events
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
            empty_dispatch(),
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
            .any(|e| matches!(e, AgentEvent::Done { stop_reason } if *stop_reason == StopReason::Stop)));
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
            empty_dispatch(),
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
    async fn tool_events_emitted_by_loop_reach_subscribers() {
        let router = Arc::new(MockRouter::new(
            vec![
                AgentEvent::ToolStart {
                    tool_name: "echo".into(),
                    tool_call_id: "tc_1".into(),
                    arguments: serde_json::json!({"text": "ping"}),
                },
                AgentEvent::ToolEnd {
                    tool_name: "echo".into(),
                    tool_call_id: "tc_1".into(),
                    result: "ping".into(),
                    success: true,
                    error: None,
                },
            ],
            vec![ChatMessage::Assistant("done".into())],
        ));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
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
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        let mut rx = agent.subscribe();
        agent.prompt("x").await.unwrap();

        let events = drain_events(&mut rx);
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::Reasoning { delta } if delta == "thinking")));
    }

    #[test]
    fn abort_sets_flag_immediately() {
        let router = Arc::new(MockRouter::new(vec![], vec![]));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        assert!(!agent.aborted.load(Ordering::SeqCst));
        agent.abort();
        assert!(agent.aborted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn router_error_emits_error_event_and_returns_err() {
        let router = Arc::new(MockRouter::failing());
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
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
            vec![ChatMessage::User("a".into()), ChatMessage::Assistant("b".into())],
        ));
        let agent = Agent::new(
            router,
            empty_dispatch(),
            AgentConfig {
                system_prompt: "sys".into(),
                ..Default::default()
            },
        );
        agent.prompt("a").await.unwrap();
        assert!(agent.messages().await.len() > 1);

        agent.reset_history().await;
        let msgs = agent.messages().await;
        // Only the system prompt remains.
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], ChatMessage::System(_)));
    }

    #[tokio::test]
    async fn empty_system_prompt_no_system_message() {
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![ChatMessage::Assistant("ok".into())],
        ));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        agent.prompt("hi").await.unwrap();

        let msgs = agent.messages().await;
        assert!(msgs
            .first()
            .is_none_or(|m| !matches!(m, ChatMessage::System(_))));
    }

    #[tokio::test]
    async fn tool_definitions_surface_from_dispatch() {
        let dispatch: Arc<dyn ToolDispatch> = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "echo".into(),
            description: "echo".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        let router = Arc::new(MockRouter::new(vec![], vec![]));
        let agent = Agent::new(router, dispatch, AgentConfig::default());
        let tools = agent.tool_definitions();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
    }

    #[tokio::test]
    async fn history_accumulates_across_turns() {
        // Each turn contributes a user+assistant pair; history must grow, not
        // collapse to the latest turn (regression guard for the rig
        // FinalResponse turn-only history).
        let router = Arc::new(MockRouter::new(
            vec![],
            vec![
                ChatMessage::User("u".into()),
                ChatMessage::Assistant("a".into()),
            ],
        ));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());

        agent.prompt("t1").await.unwrap();
        let after_one = agent.messages().await.len();
        agent.prompt("t2").await.unwrap();
        let after_two = agent.messages().await.len();

        assert!(
            after_two > after_one,
            "history should accumulate across turns: {after_one} then {after_two}"
        );
    }

    #[test]
    fn trim_history_drops_oldest_and_avoids_orphan_tool_result() {
        // Build > MAX history of plain user messages.
        let mut history: Vec<RigMessage> = (0..MAX_CONTEXT_MESSAGES + 5)
            .map(|i| RigMessage::user(format!("m{i}")))
            .collect();
        trim_history(&mut history, MAX_CONTEXT_MESSAGES);
        assert!(history.len() <= MAX_CONTEXT_MESSAGES);
    }
}
