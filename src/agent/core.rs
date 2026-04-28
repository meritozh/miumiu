use crate::agent::types::{AgentEvent, AgentState, AgentTool};
use crate::llm::router::LlmRouterTrait;
use crate::llm::types::{ChatMessage, ChatRequest, TaskType};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

const MAX_TOOL_ITERATIONS: usize = 10;
const MAX_CONTEXT_MESSAGES: usize = 20;

type ToolHandler =
    Box<dyn Fn(&serde_json::Value) -> anyhow::Result<serde_json::Value> + Send + Sync>;

pub struct Agent {
    state: Arc<RwLock<AgentState>>,
    router: Arc<dyn LlmRouterTrait>,
    tool_definitions: Vec<AgentTool>,
    tool_handlers: HashMap<String, ToolHandler>,
    event_sender: broadcast::Sender<AgentEvent>,
    aborted: Arc<AtomicBool>,
}

impl Agent {
    pub fn new(
        router: Arc<dyn LlmRouterTrait>,
        tools: Vec<AgentTool>,
        system_prompt: &str,
    ) -> Self {
        let (tx, _) = broadcast::channel(256);
        let mut messages = Vec::new();
        if !system_prompt.is_empty() {
            messages.push(ChatMessage::System(system_prompt.to_string()));
        }
        Self {
            state: Arc::new(RwLock::new(AgentState { messages })),
            router,
            tool_definitions: tools,
            tool_handlers: HashMap::new(),
            event_sender: tx,
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Register a handler function for a tool. Must be called before the agent
    /// is shared across tasks (before wrapping in `Arc`).
    pub fn register_handler<F>(&mut self, tool_name: &str, handler: F)
    where
        F: Fn(&serde_json::Value) -> anyhow::Result<serde_json::Value> + Send + Sync + 'static,
    {
        self.tool_handlers
            .insert(tool_name.to_string(), Box::new(handler));
    }

    /// Returns a snapshot of the current tool definitions.
    pub fn tool_definitions(&self) -> &[AgentTool] {
        &self.tool_definitions
    }

    /// Run one conversational turn. Appends the user message, calls the LLM,
    /// handles any tool calls in a loop, and emits events to subscribers.
    pub async fn prompt(&self, user_input: &str) -> anyhow::Result<()> {
        self.aborted.store(false, Ordering::SeqCst);

        // Append user message
        {
            let mut state = self.state.write().await;
            state
                .messages
                .push(ChatMessage::User(user_input.to_string()));
        }

        // Agent loop: call LLM, handle tool calls, repeat
        for _ in 0..MAX_TOOL_ITERATIONS {
            if self.check_aborted() {
                return Ok(());
            }

            let messages = {
                let state = self.state.read().await;
                state.messages.clone()
            };

            let request = ChatRequest {
                messages,
                task_type: TaskType::Chat,
                system_prompt: None,
                max_tokens: None,
                temperature: None,
            };

            let response = match self.router.chat(request).await {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.event_sender.send(AgentEvent::Error {
                        message: e.to_string(),
                    });
                    return Err(e);
                }
            };

            // Emit text deltas
            if let Some(ref content) = response.content {
                if !content.is_empty() {
                    let _ = self.event_sender.send(AgentEvent::TextDelta {
                        delta: content.clone(),
                    });
                }
            }

            // No tool calls → finalize
            if response.tool_calls.is_empty() {
                {
                    let mut state = self.state.write().await;
                    state
                        .messages
                        .push(ChatMessage::Assistant(response.content.unwrap_or_default()));
                    trim_context(&mut state.messages);
                }
                let _ = self.event_sender.send(AgentEvent::Done {
                    stop_reason: response.stop_reason,
                });
                return Ok(());
            }

            // Has tool calls — append the assistant message first
            {
                let mut state = self.state.write().await;
                state
                    .messages
                    .push(ChatMessage::Assistant(response.content.unwrap_or_default()));
            }

            // Execute each tool call
            for tc in &response.tool_calls {
                if self.check_aborted() {
                    return Ok(());
                }

                let _ = self.event_sender.send(AgentEvent::ToolStart {
                    tool_name: tc.name.clone(),
                    tool_call_id: tc.id.clone(),
                });

                let result_str = match self.tool_handlers.get(&tc.name) {
                    Some(handler) => match handler(&tc.arguments) {
                        Ok(val) => serde_json::to_string(&val).unwrap_or_else(|_| val.to_string()),
                        Err(e) => format!("Error: {e}"),
                    },
                    None => format!("Error: unknown tool '{}'", tc.name),
                };

                let _ = self.event_sender.send(AgentEvent::ToolEnd {
                    tool_name: tc.name.clone(),
                    tool_call_id: tc.id.clone(),
                    result: result_str.clone(),
                });

                // Append tool result message
                {
                    let mut state = self.state.write().await;
                    state.messages.push(ChatMessage::Tool {
                        tool_call_id: tc.id.clone(),
                        content: result_str,
                    });
                }
            }
            // Loop back — LLM sees the tool results on next iteration
        }

        // Exceeded iteration limit
        let _ = self.event_sender.send(AgentEvent::Error {
            message: format!("Exceeded maximum tool-call iterations ({MAX_TOOL_ITERATIONS})"),
        });
        Ok(())
    }

    /// Subscribe to agent events (text deltas, tool start/end, done, error).
    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.event_sender.subscribe()
    }

    pub fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    pub async fn reset_history(&self) {
        let mut state = self.state.write().await;
        let system = state
            .messages
            .iter()
            .find(|m| matches!(m, ChatMessage::System(_)))
            .cloned();
        state.messages.clear();
        if let Some(sys) = system {
            state.messages.push(sys);
        }
    }

    pub async fn messages(&self) -> Vec<ChatMessage> {
        let state = self.state.read().await;
        state.messages.clone()
    }

    fn check_aborted(&self) -> bool {
        if self.aborted.load(Ordering::SeqCst) {
            let _ = self.event_sender.send(AgentEvent::Error {
                message: "Aborted".to_string(),
            });
            true
        } else {
            false
        }
    }
}

/// Keep at most `MAX_CONTEXT_MESSAGES` messages, preserving the leading System
/// message if present.
fn trim_context(messages: &mut Vec<ChatMessage>) {
    if messages.len() <= MAX_CONTEXT_MESSAGES {
        return;
    }

    // Separate system prompt from the rest
    let system = messages
        .iter()
        .position(|m| matches!(m, ChatMessage::System(_)));

    let non_system_len = match system {
        Some(idx) => {
            if idx == 0 {
                messages.len() - 1
            } else {
                messages.len()
            }
        }
        None => messages.len(),
    };

    let excess = non_system_len.saturating_sub(MAX_CONTEXT_MESSAGES - 1);
    if excess == 0 {
        return;
    }

    // Remove oldest non-system messages
    let start = match system {
        Some(0) => 1,
        _ => 0,
    };
    messages.drain(start..start + excess);
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::{AssistantMessage, ToolCall};
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;

    // ── Mock router ────────────────────────────────────────────────────

    struct MockRouter {
        responses: StdMutex<Vec<AssistantMessage>>,
    }

    impl MockRouter {
        fn new(responses: Vec<AssistantMessage>) -> Self {
            Self {
                responses: StdMutex::new(responses),
            }
        }
    }

    #[async_trait]
    impl LlmRouterTrait for MockRouter {
        async fn chat(&self, _request: ChatRequest) -> anyhow::Result<AssistantMessage> {
            let mut responses = self.responses.lock().unwrap();
            if responses.is_empty() {
                return Ok(AssistantMessage {
                    content: Some("mock empty".to_string()),
                    tool_calls: vec![],
                    stop_reason: "stop".to_string(),
                });
            }
            Ok(responses.remove(0))
        }

        async fn stream(
            &self,
            _request: ChatRequest,
        ) -> anyhow::Result<tokio_stream::wrappers::ReceiverStream<AgentEvent>> {
            unimplemented!("mock stream not needed for agent tests")
        }
    }

    fn simple_response(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: Some(text.to_string()),
            tool_calls: vec![],
            stop_reason: "stop".to_string(),
        }
    }

    fn tool_call_response(text: &str, calls: Vec<ToolCall>) -> AssistantMessage {
        AssistantMessage {
            content: if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            },
            tool_calls: calls,
            stop_reason: "tool_calls".to_string(),
        }
    }

    // ── Basic prompt ───────────────────────────────────────────────────

    #[tokio::test]
    async fn prompt_emits_text_delta_and_done() {
        let router = Arc::new(MockRouter::new(vec![simple_response("Hello world")]));
        let agent = Agent::new(router, vec![], "You are a helper.");
        let mut rx = agent.subscribe();

        agent.prompt("hi").await.unwrap();

        let mut got_text = false;
        let mut got_done = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::TextDelta { delta } => {
                    assert_eq!(delta, "Hello world");
                    got_text = true;
                }
                AgentEvent::Done { stop_reason } => {
                    assert_eq!(stop_reason, "stop");
                    got_done = true;
                }
                _ => {}
            }
        }
        assert!(got_text, "should have received TextDelta");
        assert!(got_done, "should have received Done");
    }

    #[tokio::test]
    async fn prompt_appends_user_and_assistant_messages() {
        let router = Arc::new(MockRouter::new(vec![simple_response("Hi!")]));
        let agent = Agent::new(router, vec![], "system");
        agent.prompt("hello").await.unwrap();

        let msgs = agent.messages().await;
        assert!(matches!(&msgs[0], ChatMessage::System(_)));
        assert!(matches!(&msgs[1], ChatMessage::User(u) if u == "hello"));
        assert!(matches!(&msgs[2], ChatMessage::Assistant(a) if a == "Hi!"));
    }

    // ── Tool calling ───────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_call_executes_handler_and_loops() {
        // First LLM response: call a tool
        // Second LLM response: final text
        let router = Arc::new(MockRouter::new(vec![
            tool_call_response(
                "",
                vec![ToolCall {
                    id: "tc_1".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"text": "ping"}),
                }],
            ),
            simple_response("pong received"),
        ]));

        let tools = vec![AgentTool {
            name: "echo".into(),
            description: "echoes input".into(),
            parameters_schema: serde_json::json!({}),
        }];

        let mut agent = Agent::new(router, tools, "system");
        agent.register_handler("echo", |args| {
            let text = args.get("text").unwrap().as_str().unwrap();
            Ok(serde_json::json!({ "echo": text }))
        });
        let mut rx = agent.subscribe();

        agent.prompt("test tool").await.unwrap();

        let mut events: Vec<AgentEvent> = vec![];
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }

        // Expect: ToolStart, ToolEnd, TextDelta, Done
        let tool_start = events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "echo"));
        let tool_end = events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, result, .. } if tool_name == "echo" && result.contains("ping")));
        let text = events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "pong received"));
        let done = events.iter().any(|e| matches!(e, AgentEvent::Done { .. }));

        assert!(tool_start, "should have ToolStart for echo");
        assert!(tool_end, "should have ToolEnd for echo with result");
        assert!(text, "should have TextDelta from second LLM call");
        assert!(done, "should have Done");

        // Verify message history: system, user, assistant (empty), tool, assistant (final)
        let msgs = agent.messages().await;
        assert_eq!(msgs.len(), 5);
        assert!(
            matches!(&msgs[3], ChatMessage::Tool { tool_call_id, content } if tool_call_id == "tc_1" && content.contains("ping"))
        );
        assert!(matches!(&msgs[4], ChatMessage::Assistant(a) if a == "pong received"));
    }

    #[tokio::test]
    async fn unknown_tool_produces_error_result() {
        let router = Arc::new(MockRouter::new(vec![
            tool_call_response(
                "",
                vec![ToolCall {
                    id: "tc_x".into(),
                    name: "nonexistent".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            simple_response("handled"),
        ]));

        let agent = Agent::new(router, vec![], "system");
        let mut rx = agent.subscribe();
        agent.prompt("call bad tool").await.unwrap();

        let mut got_error_tool = false;
        while let Ok(e) = rx.try_recv() {
            if let AgentEvent::ToolEnd { result, .. } = &e {
                if result.contains("unknown tool") {
                    got_error_tool = true;
                }
            }
        }
        assert!(got_error_tool, "should report unknown tool");
    }

    // ── Abort ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn abort_stops_tool_loop() {
        let router = Arc::new(MockRouter::new(vec![
            tool_call_response(
                "",
                vec![ToolCall {
                    id: "tc_1".into(),
                    name: "slow".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            simple_response("done"),
        ]));

        let mut agent = Agent::new(router, vec![], "system");
        let aborted_flag = agent.aborted.clone();
        agent.register_handler("slow", move |_args| {
            aborted_flag.store(true, Ordering::SeqCst);
            Ok(serde_json::json!("ok"))
        });

        agent.prompt("hi").await.unwrap();
        assert!(agent.aborted.load(Ordering::SeqCst));
    }

    #[test]
    fn abort_sets_flag_immediately() {
        let router = Arc::new(MockRouter::new(vec![simple_response("ok")]));
        let agent = Agent::new(router, vec![], "system");
        assert!(!agent.aborted.load(Ordering::SeqCst));
        agent.abort();
        assert!(agent.aborted.load(Ordering::SeqCst));
    }

    // ── Context trimming ───────────────────────────────────────────────

    #[tokio::test]
    async fn context_trim_preserves_system_prompt() {
        let router = Arc::new(MockRouter::new(vec![
            simple_response("r1"),
            simple_response("r2"),
        ]));
        let agent = Agent::new(router, vec![], "sys");
        agent.prompt("a").await.unwrap();
        agent.prompt("b").await.unwrap();

        let msgs = agent.messages().await;
        // After two turns: system, user, asst, user, asst = 5 messages
        assert!(matches!(&msgs[0], ChatMessage::System(s) if s == "sys"));
        assert_eq!(msgs.len(), 5);
    }

    #[test]
    fn trim_context_removes_oldest_preserving_system() {
        let mut msgs: Vec<ChatMessage> = vec![ChatMessage::System("sys".into())];
        for i in 0..25 {
            msgs.push(ChatMessage::User(format!("u{i}")));
        }
        // 26 messages total
        trim_context(&mut msgs);

        // Should be <= MAX_CONTEXT_MESSAGES (20)
        assert!(msgs.len() <= MAX_CONTEXT_MESSAGES);
        // System prompt preserved
        assert!(matches!(&msgs[0], ChatMessage::System(s) if s == "sys"));
        // Newest messages kept
        assert!(matches!(msgs.last(), Some(ChatMessage::User(u)) if u == "u24"));
    }

    #[test]
    fn trim_context_no_op_when_under_limit() {
        let mut msgs: Vec<ChatMessage> = vec![
            ChatMessage::System("sys".into()),
            ChatMessage::User("hello".into()),
        ];
        trim_context(&mut msgs);
        assert_eq!(msgs.len(), 2);
    }

    // ── Iteration limit ────────────────────────────────────────────────

    #[tokio::test]
    async fn max_iterations_emits_error() {
        struct LoopRouter;
        #[async_trait]
        impl LlmRouterTrait for LoopRouter {
            async fn chat(&self, _request: ChatRequest) -> anyhow::Result<AssistantMessage> {
                Ok(tool_call_response(
                    "",
                    vec![ToolCall {
                        id: "tc_loop".into(),
                        name: "loop_tool".into(),
                        arguments: serde_json::json!({}),
                    }],
                ))
            }
            async fn stream(
                &self,
                _request: ChatRequest,
            ) -> anyhow::Result<tokio_stream::wrappers::ReceiverStream<AgentEvent>> {
                unimplemented!()
            }
        }

        let router = Arc::new(LoopRouter);
        let mut agent = Agent::new(router, vec![], "system");
        agent.register_handler("loop_tool", |_args| Ok(serde_json::json!("ok")));
        let mut rx = agent.subscribe();

        agent.prompt("trigger loop").await.unwrap();

        let mut got_limit_error = false;
        while let Ok(e) = rx.try_recv() {
            if let AgentEvent::Error { message } = &e {
                if message.contains("Exceeded maximum") {
                    got_limit_error = true;
                }
            }
        }
        assert!(got_limit_error, "should emit error on iteration limit");
    }

    // ── Empty system prompt ────────────────────────────────────────────

    #[tokio::test]
    async fn empty_system_prompt_no_system_message() {
        let router = Arc::new(MockRouter::new(vec![simple_response("ok")]));
        let agent = Agent::new(router, vec![], "");
        agent.prompt("hi").await.unwrap();

        let msgs = agent.messages().await;
        assert!(msgs
            .first()
            .is_none_or(|m| !matches!(m, ChatMessage::System(_))));
    }

    // ── Handler error ──────────────────────────────────────────────────

    #[tokio::test]
    async fn handler_error_returned_as_tool_result() {
        let router = Arc::new(MockRouter::new(vec![
            tool_call_response(
                "",
                vec![ToolCall {
                    id: "tc_e".into(),
                    name: "fail".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            simple_response("recovered"),
        ]));

        let mut agent = Agent::new(router, vec![], "system");
        agent.register_handler("fail", |_args| Err(anyhow::anyhow!("tool failed")));
        let mut rx = agent.subscribe();

        agent.prompt("cause error").await.unwrap();

        let mut got_error_result = false;
        while let Ok(e) = rx.try_recv() {
            if let AgentEvent::ToolEnd { result, .. } = &e {
                if result.contains("tool failed") {
                    got_error_result = true;
                }
            }
        }
        assert!(got_error_result);
    }
}
