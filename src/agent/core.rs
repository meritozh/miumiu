use crate::agent::dispatch::ToolDispatch;
use crate::agent::types::{AgentConfig, AgentEvent, AgentState, AgentTool};
use crate::llm::router::LlmRouterTrait;
use crate::llm::types::{
    ChatContentPart, ChatMessage, ChatRequest, StopReason, StreamChunk, TaskType,
};
use futures::StreamExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

const MAX_CONTEXT_MESSAGES: usize = 20;

pub struct Agent {
    state: Arc<RwLock<AgentState>>,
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
        let (tx, _) = broadcast::channel(256);
        let mut messages = Vec::new();
        if !config.system_prompt.is_empty() {
            messages.push(ChatMessage::System(config.system_prompt.clone()));
        }
        Self {
            state: Arc::new(RwLock::new(AgentState { messages })),
            router,
            dispatch,
            config,
            event_sender: tx,
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Snapshot of currently exposed tool definitions, sourced from the
    /// `ToolDispatch` adapter. Provided for UI callers that want to render the
    /// tool list without reaching into the dispatch object directly.
    pub fn tool_definitions(&self) -> Vec<AgentTool> {
        self.dispatch.tools()
    }

    /// Run one conversational turn. Streams the LLM response, dispatches any
    /// tool calls, and loops until the model stops calling tools.
    pub async fn prompt(&self, user_input: &str) -> anyhow::Result<()> {
        self.prompt_message(ChatMessage::User(user_input.to_string()))
            .await
    }

    pub async fn prompt_parts(&self, user_parts: Vec<ChatContentPart>) -> anyhow::Result<()> {
        self.prompt_message(ChatMessage::UserParts(user_parts))
            .await
    }

    async fn prompt_message(&self, user_message: ChatMessage) -> anyhow::Result<()> {
        self.aborted.store(false, Ordering::SeqCst);

        {
            let mut state = self.state.write().await;
            state.messages.push(user_message);
        }

        for _ in 0..self.config.max_iterations {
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
                tools: self.dispatch.tools(),
            };

            let mut stream = match self.router.stream(request).await {
                Ok(s) => s,
                Err(e) => {
                    let _ = self.event_sender.send(AgentEvent::Error {
                        message: e.to_string(),
                    });
                    return Err(e);
                }
            };

            let mut accumulated_text = String::new();
            let mut tool_calls = Vec::new();
            let mut stop_reason = StopReason::Unknown;
            let mut completed_normally = false;

            while let Some(chunk) = stream.next().await {
                match chunk {
                    StreamChunk::TextDelta(d) => {
                        accumulated_text.push_str(&d);
                        let _ = self.event_sender.send(AgentEvent::TextDelta { delta: d });
                    }
                    StreamChunk::Completed {
                        tool_calls: tc,
                        stop_reason: sr,
                    } => {
                        tool_calls = tc;
                        stop_reason = sr;
                        completed_normally = true;
                        break;
                    }
                    StreamChunk::Error(msg) => {
                        let _ = self.event_sender.send(AgentEvent::Error { message: msg });
                        return Ok(());
                    }
                }
            }

            if !completed_normally {
                let _ = self.event_sender.send(AgentEvent::Error {
                    message: "stream ended without completion".to_string(),
                });
                return Ok(());
            }

            {
                let mut state = self.state.write().await;
                state
                    .messages
                    .push(ChatMessage::Assistant(accumulated_text));
            }

            if tool_calls.is_empty() {
                {
                    let mut state = self.state.write().await;
                    trim_context(&mut state.messages);
                }
                let _ = self.event_sender.send(AgentEvent::Done { stop_reason });
                return Ok(());
            }

            for tc in &tool_calls {
                if self.check_aborted() {
                    return Ok(());
                }

                let _ = self.event_sender.send(AgentEvent::ToolStart {
                    tool_name: tc.name.clone(),
                    tool_call_id: tc.id.clone(),
                    arguments: tc.arguments.clone(),
                });

                let (result_str, success, error) =
                    match self.dispatch.dispatch(&tc.name, tc.arguments.clone()).await {
                        Ok(val) => (
                            serde_json::to_string(&val).unwrap_or_else(|_| val.to_string()),
                            true,
                            None,
                        ),
                        Err(e) => {
                            let error = e.to_string();
                            (format!("Error: {error}"), false, Some(error))
                        }
                    };

                let _ = self.event_sender.send(AgentEvent::ToolEnd {
                    tool_name: tc.name.clone(),
                    tool_call_id: tc.id.clone(),
                    result: result_str.clone(),
                    success,
                    error,
                });

                {
                    let mut state = self.state.write().await;
                    state.messages.push(ChatMessage::Tool {
                        tool_call_id: tc.id.clone(),
                        content: result_str,
                    });
                }
            }
        }

        let _ = self.event_sender.send(AgentEvent::Error {
            message: format!(
                "Exceeded maximum tool-call iterations ({})",
                self.config.max_iterations
            ),
        });
        Ok(())
    }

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

    let start = match system {
        Some(0) => 1,
        _ => 0,
    };
    messages.drain(start..start + excess);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::dispatch::testing::MockDispatch;
    use crate::agent::types::AgentTool;
    use crate::llm::types::{AssistantMessage, StopReason, ToolCall};
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;

    // ── Mock router (stream-based) ─────────────────────────────────────

    struct MockRouter {
        stream_responses: StdMutex<Vec<Vec<StreamChunk>>>,
    }

    impl MockRouter {
        fn with_streams(streams: Vec<Vec<StreamChunk>>) -> Self {
            Self {
                stream_responses: StdMutex::new(streams),
            }
        }
    }

    #[async_trait]
    impl LlmRouterTrait for MockRouter {
        async fn chat(&self, _request: ChatRequest) -> anyhow::Result<AssistantMessage> {
            unimplemented!("MockRouter only implements stream() in B'+");
        }

        async fn stream(
            &self,
            _request: ChatRequest,
        ) -> anyhow::Result<ReceiverStream<StreamChunk>> {
            let mut streams = self.stream_responses.lock().unwrap();
            let chunks = if streams.is_empty() {
                vec![StreamChunk::Completed {
                    tool_calls: vec![],
                    stop_reason: StopReason::Stop,
                }]
            } else {
                streams.remove(0)
            };
            let (tx, rx) = mpsc::channel(256);
            tokio::spawn(async move {
                for chunk in chunks {
                    if tx.send(chunk).await.is_err() {
                        return;
                    }
                }
            });
            Ok(ReceiverStream::new(rx))
        }
    }

    // ── Helpers ────────────────────────────────────────────────────────

    fn text_chunks(text: &str) -> Vec<StreamChunk> {
        vec![
            StreamChunk::TextDelta(text.to_string()),
            StreamChunk::Completed {
                tool_calls: vec![],
                stop_reason: StopReason::Stop,
            },
        ]
    }

    fn tool_call_chunks(text: &str, calls: Vec<ToolCall>) -> Vec<StreamChunk> {
        let mut chunks = Vec::new();
        if !text.is_empty() {
            chunks.push(StreamChunk::TextDelta(text.to_string()));
        }
        chunks.push(StreamChunk::Completed {
            tool_calls: calls,
            stop_reason: StopReason::ToolCalls,
        });
        chunks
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

    // ── Existing tests (migrated) ──────────────────────────────────────

    #[tokio::test]
    async fn prompt_emits_text_delta_and_done() {
        let router = Arc::new(MockRouter::with_streams(vec![text_chunks("Hello world")]));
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
        let got_text = events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "Hello world"));
        let got_done = events.iter().any(
            |e| matches!(e, AgentEvent::Done { stop_reason } if *stop_reason == StopReason::Stop),
        );
        assert!(got_text);
        assert!(got_done);
    }

    #[tokio::test]
    async fn prompt_appends_user_and_assistant_messages() {
        let router = Arc::new(MockRouter::with_streams(vec![text_chunks("Hi!")]));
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
        assert!(matches!(&msgs[0], ChatMessage::System(_)));
        assert!(matches!(&msgs[1], ChatMessage::User(u) if u == "hello"));
        assert!(matches!(&msgs[2], ChatMessage::Assistant(a) if a == "Hi!"));
    }

    #[tokio::test]
    async fn tool_call_executes_dispatch_and_loops() {
        let router = Arc::new(MockRouter::with_streams(vec![
            tool_call_chunks(
                "",
                vec![ToolCall {
                    id: "tc_1".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"text": "ping"}),
                }],
            ),
            text_chunks("pong received"),
        ]));

        let dispatch_concrete = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "echo".into(),
            description: "echoes input".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        dispatch_concrete.set_handler(|name, args| {
            assert_eq!(name, "echo");
            Ok(serde_json::json!({"echo": args.get("text").cloned().unwrap_or_default()}))
        });
        let dispatch: Arc<dyn ToolDispatch> = dispatch_concrete.clone();

        let agent = Agent::new(
            router,
            dispatch,
            AgentConfig {
                system_prompt: "system".into(),
                ..Default::default()
            },
        );
        let mut rx = agent.subscribe();

        agent.prompt("test tool").await.unwrap();

        let events = drain_events(&mut rx);
        let tool_start = events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "echo"));
        let tool_end = events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, result, .. } if tool_name == "echo" && result.contains("ping")));
        let text = events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "pong received"));
        let done = events.iter().any(|e| matches!(e, AgentEvent::Done { .. }));

        assert!(tool_start);
        assert!(tool_end);
        assert!(text);
        assert!(done);

        let msgs = agent.messages().await;
        assert_eq!(msgs.len(), 5);
        assert!(
            matches!(&msgs[3], ChatMessage::Tool { tool_call_id, content } if tool_call_id == "tc_1" && content.contains("ping"))
        );
        assert!(matches!(&msgs[4], ChatMessage::Assistant(a) if a == "pong received"));
    }

    #[tokio::test]
    async fn unknown_tool_produces_error_result() {
        let router = Arc::new(MockRouter::with_streams(vec![
            tool_call_chunks(
                "",
                vec![ToolCall {
                    id: "tc_x".into(),
                    name: "nonexistent".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            text_chunks("handled"),
        ]));

        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        let mut rx = agent.subscribe();
        agent.prompt("call bad tool").await.unwrap();

        let events = drain_events(&mut rx);
        let got_unknown = events.iter().any(
            |e| matches!(e, AgentEvent::ToolEnd { result, .. } if result.contains("unknown tool")),
        );
        assert!(got_unknown);
    }

    #[tokio::test]
    async fn abort_stops_tool_loop() {
        // Stream 1: tool call (which we'll dispatch and use to flip the abort flag).
        // Stream 2: would emit "done" if iteration 1 ran — it must NOT run because
        // check_aborted at the top of iter 1 short-circuits the loop.
        let router = Arc::new(MockRouter::with_streams(vec![
            tool_call_chunks(
                "",
                vec![ToolCall {
                    id: "tc_1".into(),
                    name: "slow".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            text_chunks("done"),
        ]));

        let dispatch_concrete = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "slow".into(),
            description: "slow".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        let dispatch: Arc<dyn ToolDispatch> = dispatch_concrete.clone();
        let agent = Agent::new(router, dispatch, AgentConfig::default());

        // The handler stores into the AGENT's own aborted flag, which is what the
        // loop's check_aborted reads. This is the actual regression guard.
        let aborted = agent.aborted.clone();
        dispatch_concrete.set_handler(move |_, _| {
            aborted.store(true, Ordering::SeqCst);
            Ok(serde_json::json!("ok"))
        });

        let mut rx = agent.subscribe();
        agent.prompt("hi").await.unwrap();

        // Verify the agent's own flag is set.
        assert!(agent.aborted.load(Ordering::SeqCst));

        // Verify iteration 1 never ran: no "done" text and an Aborted error event was emitted.
        let events = drain_events(&mut rx);
        let saw_done_text = events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "done"));
        let saw_aborted_error = events
            .iter()
            .any(|e| matches!(e, AgentEvent::Error { message } if message == "Aborted"));
        assert!(!saw_done_text, "iter 1 should not have run");
        assert!(saw_aborted_error, "Aborted error should have been emitted");
    }

    #[test]
    fn abort_sets_flag_immediately() {
        let router = Arc::new(MockRouter::with_streams(vec![]));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        assert!(!agent.aborted.load(Ordering::SeqCst));
        agent.abort();
        assert!(agent.aborted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn context_trim_preserves_system_prompt() {
        let router = Arc::new(MockRouter::with_streams(vec![
            text_chunks("r1"),
            text_chunks("r2"),
        ]));
        let agent = Agent::new(
            router,
            empty_dispatch(),
            AgentConfig {
                system_prompt: "sys".into(),
                ..Default::default()
            },
        );
        agent.prompt("a").await.unwrap();
        agent.prompt("b").await.unwrap();

        let msgs = agent.messages().await;
        assert!(matches!(&msgs[0], ChatMessage::System(s) if s == "sys"));
        assert_eq!(msgs.len(), 5);
    }

    #[test]
    fn trim_context_removes_oldest_preserving_system() {
        let mut msgs: Vec<ChatMessage> = vec![ChatMessage::System("sys".into())];
        for i in 0..25 {
            msgs.push(ChatMessage::User(format!("u{i}")));
        }
        trim_context(&mut msgs);
        assert!(msgs.len() <= MAX_CONTEXT_MESSAGES);
        assert!(matches!(&msgs[0], ChatMessage::System(s) if s == "sys"));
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

    #[tokio::test]
    async fn max_iterations_emits_error() {
        let chunks_per_iter = tool_call_chunks(
            "",
            vec![ToolCall {
                id: "tc_loop".into(),
                name: "loop_tool".into(),
                arguments: serde_json::json!({}),
            }],
        );
        let streams = (0..10).map(|_| chunks_per_iter.clone()).collect();
        let router = Arc::new(MockRouter::with_streams(streams));

        let dispatch_concrete = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "loop_tool".into(),
            description: "loops".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        dispatch_concrete.set_handler(|_, _| Ok(serde_json::json!("ok")));
        let dispatch: Arc<dyn ToolDispatch> = dispatch_concrete.clone();

        let agent = Agent::new(router, dispatch, AgentConfig::default());
        let mut rx = agent.subscribe();

        agent.prompt("trigger loop").await.unwrap();

        let events = drain_events(&mut rx);
        let got_limit = events.iter().any(
            |e| matches!(e, AgentEvent::Error { message } if message.contains("Exceeded maximum")),
        );
        assert!(got_limit);
    }

    #[tokio::test]
    async fn empty_system_prompt_no_system_message() {
        let router = Arc::new(MockRouter::with_streams(vec![text_chunks("ok")]));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        agent.prompt("hi").await.unwrap();

        let msgs = agent.messages().await;
        assert!(msgs
            .first()
            .is_none_or(|m| !matches!(m, ChatMessage::System(_))));
    }

    #[tokio::test]
    async fn malformed_tool_arguments_surfaced_to_dispatch() {
        let bad_args = serde_json::json!({
            "__tool_arg_parse_error": "expected value at line 1 column 1",
            "__raw_arguments": "not json",
        });
        let router = Arc::new(MockRouter::with_streams(vec![
            tool_call_chunks(
                "",
                vec![ToolCall {
                    id: "tc_bad".into(),
                    name: "echo".into(),
                    arguments: bad_args,
                }],
            ),
            text_chunks("recovered"),
        ]));

        let dispatch_concrete = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "echo".into(),
            description: "echo".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        dispatch_concrete.set_handler(|_, args| {
            if args.get("__tool_arg_parse_error").is_some() {
                Err(anyhow::anyhow!("invalid arguments JSON"))
            } else {
                Ok(serde_json::json!("ok"))
            }
        });
        let dispatch: Arc<dyn ToolDispatch> = dispatch_concrete.clone();

        let agent = Agent::new(router, dispatch, AgentConfig::default());
        let mut rx = agent.subscribe();
        agent.prompt("malformed").await.unwrap();

        let events = drain_events(&mut rx);
        let got_parse_error = events.iter().any(|e| {
            matches!(e, AgentEvent::ToolEnd { result, .. } if result.contains("invalid arguments JSON"))
        });
        assert!(got_parse_error);
    }

    #[tokio::test]
    async fn handler_error_returned_as_tool_result() {
        let router = Arc::new(MockRouter::with_streams(vec![
            tool_call_chunks(
                "",
                vec![ToolCall {
                    id: "tc_e".into(),
                    name: "fail".into(),
                    arguments: serde_json::json!({}),
                }],
            ),
            text_chunks("recovered"),
        ]));

        let dispatch_concrete = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "fail".into(),
            description: "fail".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        dispatch_concrete.set_handler(|_, _| Err(anyhow::anyhow!("tool failed")));
        let dispatch: Arc<dyn ToolDispatch> = dispatch_concrete.clone();

        let agent = Agent::new(router, dispatch, AgentConfig::default());
        let mut rx = agent.subscribe();
        agent.prompt("cause error").await.unwrap();

        let events = drain_events(&mut rx);
        let got_err = events.iter().any(
            |e| matches!(e, AgentEvent::ToolEnd { result, .. } if result.contains("tool failed")),
        );
        assert!(got_err);
    }

    #[tokio::test]
    async fn tool_definitions_are_propagated_into_chat_request() {
        struct CapturingRouter {
            captured: StdMutex<Option<Vec<AgentTool>>>,
        }
        #[async_trait]
        impl LlmRouterTrait for CapturingRouter {
            async fn chat(&self, _: ChatRequest) -> anyhow::Result<AssistantMessage> {
                unimplemented!()
            }
            async fn stream(
                &self,
                request: ChatRequest,
            ) -> anyhow::Result<ReceiverStream<StreamChunk>> {
                *self.captured.lock().unwrap() = Some(request.tools.clone());
                let (tx, rx) = mpsc::channel(8);
                tokio::spawn(async move {
                    let _ = tx
                        .send(StreamChunk::Completed {
                            tool_calls: vec![],
                            stop_reason: StopReason::Stop,
                        })
                        .await;
                });
                Ok(ReceiverStream::new(rx))
            }
        }

        let router = Arc::new(CapturingRouter {
            captured: StdMutex::new(None),
        });
        let dispatch: Arc<dyn ToolDispatch> = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "echo".into(),
            description: "echo".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        let agent = Agent::new(router.clone(), dispatch, AgentConfig::default());
        agent.prompt("hi").await.unwrap();

        let captured = router.captured.lock().unwrap().clone().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].name, "echo");
    }

    // ── New streaming-specific tests ───────────────────────────────────

    #[tokio::test]
    async fn stream_emits_text_deltas_before_done() {
        let router = Arc::new(MockRouter::with_streams(vec![vec![
            StreamChunk::TextDelta("Hello".into()),
            StreamChunk::TextDelta(" world".into()),
            StreamChunk::Completed {
                tool_calls: vec![],
                stop_reason: StopReason::Stop,
            },
        ]]));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        let mut rx = agent.subscribe();

        agent.prompt("hi").await.unwrap();

        let events = drain_events(&mut rx);
        let first_pos = events
            .iter()
            .position(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "Hello"))
            .unwrap();
        let second_pos = events
            .iter()
            .position(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == " world"))
            .unwrap();
        let done_pos = events
            .iter()
            .position(|e| matches!(e, AgentEvent::Done { .. }))
            .unwrap();
        assert!(first_pos < second_pos);
        assert!(second_pos < done_pos);
    }

    #[tokio::test]
    async fn mid_stream_error_ends_turn() {
        let router = Arc::new(MockRouter::with_streams(vec![vec![
            StreamChunk::TextDelta("hi".into()),
            StreamChunk::Error("boom".into()),
        ]]));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        let mut rx = agent.subscribe();
        agent.prompt("x").await.unwrap();

        let events = drain_events(&mut rx);
        let got_err = events
            .iter()
            .any(|e| matches!(e, AgentEvent::Error { message } if message == "boom"));
        let got_done = events.iter().any(|e| matches!(e, AgentEvent::Done { .. }));
        assert!(got_err);
        assert!(!got_done);
    }

    #[tokio::test]
    async fn stream_truncated_without_completed() {
        let router = Arc::new(MockRouter::with_streams(vec![vec![
            StreamChunk::TextDelta("partial".into()),
        ]]));
        let agent = Agent::new(router, empty_dispatch(), AgentConfig::default());
        let mut rx = agent.subscribe();
        agent.prompt("x").await.unwrap();

        let events = drain_events(&mut rx);
        let got_truncation = events.iter().any(|e| {
            matches!(e, AgentEvent::Error { message } if message.contains("stream ended without completion"))
        });
        assert!(got_truncation);
    }

    #[tokio::test]
    async fn agent_config_respects_custom_iteration_limit() {
        let chunks_per_iter = tool_call_chunks(
            "",
            vec![ToolCall {
                id: "tc".into(),
                name: "loop_tool".into(),
                arguments: serde_json::json!({}),
            }],
        );
        let streams = (0..3).map(|_| chunks_per_iter.clone()).collect();
        let router = Arc::new(MockRouter::with_streams(streams));

        let dispatch_concrete = Arc::new(MockDispatch::new(vec![AgentTool {
            name: "loop_tool".into(),
            description: "loops".into(),
            parameters_schema: serde_json::json!({}),
        }]));
        dispatch_concrete.set_handler(|_, _| Ok(serde_json::json!("ok")));
        let dispatch: Arc<dyn ToolDispatch> = dispatch_concrete.clone();

        let agent = Agent::new(
            router,
            dispatch.clone(),
            AgentConfig {
                max_iterations: 3,
                ..Default::default()
            },
        );
        let mut rx = agent.subscribe();
        agent.prompt("loop").await.unwrap();

        let events = drain_events(&mut rx);
        let got_limit = events.iter().any(|e| {
            matches!(e, AgentEvent::Error { message } if message.contains("Exceeded maximum tool-call iterations (3)"))
        });
        assert!(got_limit);
    }
}
