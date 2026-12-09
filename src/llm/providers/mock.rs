//! Test double implementing `ModelClient` for agent loop, context, and work tests.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use miumiu_contracts::llm::{StopReason, TokenUsage};
use miumiu_contracts::model::{
    AssistantContent, ModelClient, ModelError, ModelRequest, ModelResponse, ModelStream,
    ModelStreamEvent, ModelToolCall,
};

#[derive(Debug, Clone)]
pub enum MockStreamEvent {
    Text(String),
    Reasoning(String),
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
    },
    StopReason(StopReason),
    FinalUsage(TokenUsage),
}

impl MockStreamEvent {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub fn reasoning(delta: impl Into<String>) -> Self {
        Self::Reasoning(delta.into())
    }

    pub fn tool_call(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: serde_json::Value,
    ) -> Self {
        Self::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    pub fn final_response(usage: TokenUsage) -> Self {
        Self::FinalUsage(usage)
    }

    pub fn final_response_with_default_usage() -> Self {
        Self::FinalUsage(TokenUsage::default())
    }

    pub fn final_response_with_total_tokens(total: u64) -> Self {
        Self::FinalUsage(TokenUsage {
            input_tokens: total / 2,
            output_tokens: total - total / 2,
            total_tokens: total,
            ..Default::default()
        })
    }

    pub fn stop_reason(reason: StopReason) -> Self {
        Self::StopReason(reason)
    }
}

#[derive(Clone, Default)]
pub struct MockModel {
    turns: Arc<Mutex<VecDeque<Vec<MockStreamEvent>>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl MockModel {
    pub fn from_stream_turns(turns: impl IntoIterator<Item = Vec<MockStreamEvent>>) -> Self {
        Self {
            turns: Arc::new(Mutex::new(turns.into_iter().collect())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn next_turn(&self, request: ModelRequest) -> Result<Vec<MockStreamEvent>, ModelError> {
        self.requests.lock().unwrap().push(request);
        self.turns
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ModelError::Protocol("MockModel ran out of scripted turns".into()))
    }
}

fn build_events(events: Vec<MockStreamEvent>) -> (Vec<ModelStreamEvent>, ModelResponse) {
    let mut stream_events = Vec::new();
    let mut text_buf = String::new();
    let mut content = Vec::new();
    let mut usage = None;
    let mut explicit_stop = None;

    for event in events {
        match event {
            MockStreamEvent::Text(delta) => {
                text_buf.push_str(&delta);
                stream_events.push(ModelStreamEvent::TextDelta(delta));
            }
            MockStreamEvent::Reasoning(delta) => {
                stream_events.push(ModelStreamEvent::ReasoningDelta(delta));
            }
            MockStreamEvent::ToolCall {
                id,
                name,
                arguments,
            } => {
                if !text_buf.is_empty() {
                    content.push(AssistantContent::Text {
                        text: std::mem::take(&mut text_buf),
                    });
                }
                let tc = ModelToolCall::new(id, name, arguments);
                content.push(AssistantContent::ToolCall(tc.clone()));
                stream_events.push(ModelStreamEvent::ToolCall(tc));
            }
            MockStreamEvent::StopReason(reason) => explicit_stop = Some(reason),
            MockStreamEvent::FinalUsage(u) => usage = Some(u),
        }
    }
    if !text_buf.is_empty() {
        content.push(AssistantContent::Text { text: text_buf });
    }
    let has_tool_calls = content
        .iter()
        .any(|c| matches!(c, AssistantContent::ToolCall(_)));
    let stop_reason = explicit_stop.unwrap_or(if has_tool_calls {
        StopReason::ToolCalls
    } else {
        StopReason::Stop
    });
    let response = ModelResponse {
        message_id: None,
        content,
        stop_reason,
        usage,
    };
    stream_events.push(ModelStreamEvent::Completed(response.clone()));
    (stream_events, response)
}

#[async_trait::async_trait]
impl ModelClient for MockModel {
    fn model_id(&self) -> &str {
        "mock-model"
    }

    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        let turn = self.next_turn(request)?;
        let (_, response) = build_events(turn);
        Ok(response)
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
        let turn = self.next_turn(request)?;
        let (stream_events, _) = build_events(turn);
        Ok(Box::pin(futures::stream::iter(
            stream_events.into_iter().map(Ok),
        )))
    }
}
