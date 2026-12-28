//! Native Anthropic Messages API client (`POST {base_url}/v1/messages`).

use std::collections::BTreeMap;

use futures::StreamExt;
use miumiu_core::llm::{ReasoningEffort, StopReason, TokenUsage};
use miumiu_core::model::{
    AssistantContent, ModelClient, ModelError, ModelMessage, ModelRequest, ModelResponse,
    ModelStream, ModelStreamEvent, ModelToolCall, ReasoningProviderKind, ToolResultContent,
    UserContent,
};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{json, Value};

use super::sse::{build_http_client, check_http_status, resolve_image_base64, sse_events};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u64 = 8_192;

#[derive(Clone)]
pub struct AnthropicModel {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model_id: String,
    session_id: Option<String>,
}

impl AnthropicModel {
    pub fn new(
        base_url: Option<&str>,
        api_key: String,
        model_id: String,
        session_id: Option<String>,
    ) -> Result<Self, ModelError> {
        let client = build_http_client()?;
        Ok(Self {
            client,
            endpoint: normalize_endpoint(base_url),
            api_key,
            model_id,
            session_id: session_id
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty()),
        })
    }

    fn headers(&self) -> Result<HeaderMap, ModelError> {
        let mut headers = HeaderMap::new();
        let api_key = HeaderValue::from_str(&self.api_key).map_err(|error| {
            ModelError::InvalidRequest(format!("invalid Anthropic API key header: {error}"))
        })?;
        headers.insert("x-api-key", api_key);
        headers.insert(
            "anthropic-version",
            HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Some(session_id) = &self.session_id {
            let value = HeaderValue::from_str(session_id).map_err(|error| {
                ModelError::InvalidRequest(format!("invalid x-session-id value: {error}"))
            })?;
            headers.insert("x-session-id", value);
        }
        Ok(headers)
    }

    pub(super) fn build_body(&self, request: &ModelRequest, stream: bool) -> Result<Value, ModelError> {
        let model = if request.model.trim().is_empty() {
            &self.model_id
        } else {
            request.model.as_str()
        };
        let max_tokens = request
            .max_tokens
            .or_else(|| request.model_output_limit.filter(|&n| n > 0).map(u64::from))
            .unwrap_or(DEFAULT_MAX_TOKENS)
            .max(1);

        let thinking = if request.supports_reasoning {
            request
                .reasoning_effort
                .and_then(|effort| thinking_budget(effort, max_tokens))
        } else {
            None
        };

        let mut system_texts = Vec::new();
        if let Some(system) = request
            .system
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            system_texts.push(system.to_owned());
        }
        for message in &request.messages {
            if let ModelMessage::System { content } = message {
                if !content.trim().is_empty() {
                    system_texts.push(content.clone());
                }
            }
        }

        let mut messages = Vec::<AnthropicMessage>::new();
        for (index, message) in request.messages.iter().enumerate() {
            // Mark before merging consecutive user blocks, so BP2 stays at
            // the previous turn even when the current turn adds tool results.
            if index == request.history_len {
                mark_frontier(&mut messages);
            }
            match message {
                ModelMessage::System { .. } => {}
                ModelMessage::User { content } => {
                    let blocks = convert_user_content(content)?;
                    push_or_merge(&mut messages, "user", blocks);
                }
                ModelMessage::Assistant { content, .. } => {
                    let blocks = convert_assistant_content(content);
                    push_or_merge(&mut messages, "assistant", blocks);
                }
            }
        }

        if messages.is_empty() {
            return Err(ModelError::InvalidRequest(
                "Anthropic Messages request must contain at least one user or assistant message"
                    .into(),
            ));
        }

        // BP3 advances with the step. Leave the fourth slot unused.
        mark_frontier(&mut messages);

        let mut body = json!({
            "model": model,
            "max_tokens": max_tokens,
            "stream": stream,
            "messages": messages.into_iter().map(|m| json!({
                "role": m.role,
                "content": m.content,
            })).collect::<Vec<_>>(),
        });

        if !system_texts.is_empty() {
            let mut system_blocks: Vec<Value> = system_texts
                .into_iter()
                .map(|text| json!({ "type": "text", "text": text }))
                .collect();
            if let Some(last) = system_blocks.last_mut() {
                last["cache_control"] = json!({ "type": "ephemeral", "ttl": "1h" });
            }
            body["system"] = Value::Array(system_blocks);
        }

        if !request.tools.is_empty() {
            let mut tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    })
                })
                .collect();
            for tool in &mut tools {
                tool["input_schema"].sort_all_objects();
            }
            // BP1 covers tools then system. With no system, end it on tools.
            if let Some(last) = tools.last_mut().filter(|_| body.get("system").is_none()) {
                last["cache_control"] = json!({ "type": "ephemeral", "ttl": "1h" });
            }
            body["tools"] = Value::Array(tools);
        }

        if let Some(budget_tokens) = thinking {
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget_tokens,
            });
        } else if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }

        Ok(body)
    }
}

#[async_trait::async_trait]
impl ModelClient for AnthropicModel {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        let headers = self.headers()?;
        let body = self.build_body(&request, false)?;
        let resp = self
            .client
            .post(&self.endpoint)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|error| ModelError::Transport(error.to_string()))?;
        let resp = check_http_status(resp).await?;
        let payload: Value = resp
            .json()
            .await
            .map_err(|error| ModelError::Protocol(format!("invalid Anthropic JSON response: {error}")))?;
        parse_complete_response(&payload)
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
        let headers = self.headers()?;
        let body = self.build_body(&request, true)?;
        let resp = self
            .client
            .post(&self.endpoint)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|error| ModelError::Transport(error.to_string()))?;
        let resp = check_http_status(resp).await?;

        let raw_events = sse_events(resp);
        let state = AnthropicStreamState {
            events: raw_events,
            pending: std::collections::VecDeque::new(),
            message_id: None,
            blocks: BTreeMap::new(),
            completed_blocks: Vec::new(),
            usage: RawAnthropicUsage::default(),
            stop_reason: None,
            completed_emitted: false,
            done: false,
        };

        Ok(Box::pin(futures::stream::unfold(state, |mut state| async move {
            loop {
                if let Some(item) = state.pending.pop_front() {
                    return Some((item, state));
                }
                if state.done {
                    return None;
                }
                match state.events.next().await {
                    Some(Ok(sse)) => {
                        if let Err(error) = state.handle_sse(sse.event.as_deref(), &sse.data) {
                            state.done = true;
                            return Some((Err(error), state));
                        }
                    }
                    Some(Err(error)) => {
                        state.done = true;
                        return Some((Err(error), state));
                    }
                    None => {
                        state.done = true;
                        if !state.completed_emitted {
                            if state.stop_reason.is_some() {
                                state.emit_completed();
                                continue;
                            }
                            return Some((
                                Err(ModelError::Stream(
                                    "Anthropic stream closed before message completion".into(),
                                )),
                                state,
                            ));
                        }
                        return None;
                    }
                }
            }
        })))
    }
}

struct AnthropicMessage {
    role: &'static str,
    content: Vec<Value>,
}

fn mark_frontier(messages: &mut [AnthropicMessage]) {
    let blocks = messages.iter_mut().rev().flat_map(|m| m.content.iter_mut().rev());
    let mut eligible = blocks.filter(|block| match block["type"].as_str() {
        Some("text") => block["text"].as_str().is_some_and(|text| !text.is_empty()),
        Some("tool_use" | "tool_result" | "image") => true,
        _ => false, // Thinking and redacted thinking cannot carry a marker.
    });
    if let Some(block) = eligible.next() {
        block["cache_control"] = json!({"type":"ephemeral"});
    }
}

fn push_or_merge(messages: &mut Vec<AnthropicMessage>, role: &'static str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut().filter(|m| m.role == role) {
        last.content.extend(blocks);
    } else {
        messages.push(AnthropicMessage {
            role,
            content: blocks,
        });
    }
}

fn normalize_endpoint(base_url: Option<&str>) -> String {
    let base = base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/');
    if base.ends_with("/v1/messages") {
        base.to_owned()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn thinking_budget(effort: ReasoningEffort, max_tokens: u64) -> Option<u64> {
    let desired = match effort {
        ReasoningEffort::Low => 2_048_u64,
        ReasoningEffort::Medium => 8_192_u64,
        ReasoningEffort::High => 16_384_u64,
        ReasoningEffort::XHigh => 24_576_u64,
        ReasoningEffort::Max => 32_768_u64,
    };
    if max_tokens > 2_048 {
        Some(desired.min(max_tokens.saturating_sub(1_024)).max(1_024))
    } else if max_tokens > 1_024 {
        Some(1_024)
    } else {
        None
    }
}

fn convert_user_content(content: &[UserContent]) -> Result<Vec<Value>, ModelError> {
    let mut blocks = Vec::with_capacity(content.len());
    for item in content {
        match item {
            UserContent::Text { text } => {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            UserContent::Image { source } => {
                let (media_type, data) = resolve_image_base64(source)?;
                blocks.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": data,
                    }
                }));
            }
            UserContent::ToolResult {
                id,
                call_id,
                content,
                is_error,
            } => {
                let tool_use_id = call_id.as_deref().unwrap_or(id);
                let mut result_blocks = Vec::with_capacity(content.len().max(1));
                for part in content {
                    match part {
                        ToolResultContent::Text { text } => {
                            result_blocks.push(json!({ "type": "text", "text": text }));
                        }
                        ToolResultContent::Image { source } => {
                            let (media_type, data) = resolve_image_base64(source)?;
                            result_blocks.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": media_type,
                                    "data": data,
                                }
                            }));
                        }
                    }
                }
                if result_blocks.is_empty() {
                    result_blocks.push(json!({ "type": "text", "text": "" }));
                }
                let mut obj = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": result_blocks,
                });
                if *is_error {
                    obj["is_error"] = Value::Bool(true);
                }
                blocks.push(obj);
            }
        }
    }
    Ok(blocks)
}

fn convert_assistant_content(content: &[AssistantContent]) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(content.len());
    for item in content {
        match item {
            AssistantContent::Reasoning {
                text,
                signature,
                encrypted,
                provider_kind,
                ..
            } => match provider_kind {
                Some(ReasoningProviderKind::AnthropicThinking) => {
                    if let (Some(thinking), Some(sig)) = (text, signature) {
                        if !sig.is_empty() {
                            blocks.push(json!({
                                "type": "thinking",
                                "thinking": thinking,
                                "signature": sig,
                            }));
                        }
                    }
                }
                Some(ReasoningProviderKind::AnthropicRedacted) => {
                    if let Some(data) = encrypted {
                        blocks.push(json!({
                            "type": "redacted_thinking",
                            "data": data,
                        }));
                    }
                }
                Some(ReasoningProviderKind::OpenAiResponses) | None => {}
            },
            AssistantContent::Text { text } => {
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            AssistantContent::ToolCall(tc) => {
                let input = if tc.arguments.is_object() {
                    tc.arguments.clone()
                } else {
                    json!({})
                };
                blocks.push(json!({
                    "type": "tool_use",
                    "id": tc.correlation_id(),
                    "name": tc.name,
                    "input": input,
                }));
            }
        }
    }
    blocks
}

#[derive(Default)]
struct RawAnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

impl RawAnthropicUsage {
    fn from_value(val: &Value) -> Self {
        Self {
            input_tokens: val.get("input_tokens").and_then(Value::as_u64),
            output_tokens: val.get("output_tokens").and_then(Value::as_u64),
            cache_read_input_tokens: val.get("cache_read_input_tokens").and_then(Value::as_u64),
            cache_creation_input_tokens: val
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64),
        }
    }

    fn merge(&mut self, next: &Value) {
        let parsed = Self::from_value(next);
        if parsed.input_tokens.is_some() {
            self.input_tokens = parsed.input_tokens;
        }
        if parsed.output_tokens.is_some() {
            self.output_tokens = parsed.output_tokens;
        }
        if parsed.cache_read_input_tokens.is_some() {
            self.cache_read_input_tokens = parsed.cache_read_input_tokens;
        }
        if parsed.cache_creation_input_tokens.is_some() {
            self.cache_creation_input_tokens = parsed.cache_creation_input_tokens;
        }
    }

    fn into_token_usage(self) -> Option<TokenUsage> {
        if self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_input_tokens.is_none()
            && self.cache_creation_input_tokens.is_none()
        {
            return None;
        }
        let uncached = self.input_tokens.unwrap_or(0);
        let cache_read = self.cache_read_input_tokens;
        let cache_write = self.cache_creation_input_tokens;
        let input_tokens = uncached
            .saturating_add(cache_read.unwrap_or(0))
            .saturating_add(cache_write.unwrap_or(0));
        let output_tokens = self.output_tokens.unwrap_or(0);
        Some(TokenUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
            cached_input_tokens: cache_read,
            cache_write_tokens: cache_write,
            reasoning_tokens: None,
        })
    }
}

fn map_stop_reason(raw: Option<&str>, has_tool_calls: bool) -> StopReason {
    match raw {
        Some("end_turn" | "stop_sequence") => StopReason::Stop,
        Some("tool_use") => StopReason::ToolCalls,
        Some("max_tokens" | "model_context_window_exceeded") => StopReason::Length,
        Some("refusal") => StopReason::ContentFilter,
        Some(other) => StopReason::Other(other.to_owned()),
        None if has_tool_calls => StopReason::ToolCalls,
        None => StopReason::Unknown,
    }
}

fn parse_complete_response(payload: &Value) -> Result<ModelResponse, ModelError> {
    let message_id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut content = Vec::new();
    let blocks = payload
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| ModelError::Protocol("Anthropic response missing content array".into()))?;
    for block in blocks {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                content.push(AssistantContent::Text { text });
            }
            "thinking" => {
                let text = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let signature = block
                    .get("signature")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                content.push(AssistantContent::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    text,
                    signature,
                    encrypted: None,
                    provider_kind: Some(ReasoningProviderKind::AnthropicThinking),
                });
            }
            "redacted_thinking" => {
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                content.push(AssistantContent::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    text: None,
                    signature: None,
                    encrypted: data,
                    provider_kind: Some(ReasoningProviderKind::AnthropicRedacted),
                });
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ModelError::Protocol("tool_use block missing id".into()))?;
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ModelError::Protocol("tool_use block missing name".into()))?;
                let arguments = block.get("input").cloned().unwrap_or_else(|| json!({}));
                content.push(AssistantContent::ToolCall(ModelToolCall::new(
                    id, name, arguments,
                )));
            }
            _ => {}
        }
    }

    let has_tool_calls = content
        .iter()
        .any(|c| matches!(c, AssistantContent::ToolCall(_)));
    let stop_reason = map_stop_reason(
        payload.get("stop_reason").and_then(Value::as_str),
        has_tool_calls,
    );
    let usage = payload
        .get("usage")
        .map(RawAnthropicUsage::from_value)
        .and_then(RawAnthropicUsage::into_token_usage);

    Ok(ModelResponse {
        message_id,
        content,
        stop_reason,
        usage,
    })
}

enum BlockBuilder {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    Redacted(String),
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
        initial_input: Option<Value>,
    },
}

struct AnthropicStreamState {
    events: std::pin::Pin<
        Box<dyn futures::Stream<Item = Result<super::sse::SseEvent, ModelError>> + Send>,
    >,
    pending: std::collections::VecDeque<Result<ModelStreamEvent, ModelError>>,
    message_id: Option<String>,
    blocks: BTreeMap<usize, BlockBuilder>,
    completed_blocks: Vec<AssistantContent>,
    usage: RawAnthropicUsage,
    stop_reason: Option<String>,
    completed_emitted: bool,
    done: bool,
}

impl AnthropicStreamState {
    fn handle_sse(&mut self, sse_event: Option<&str>, data: &str) -> Result<(), ModelError> {
        let payload: Value = serde_json::from_str(data)
            .map_err(|error| ModelError::Protocol(format!("invalid Anthropic SSE JSON: {error}")))?;
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .or(sse_event)
            .unwrap_or("");
        match event_type {
            "ping" => {}
            "message_start" => {
                if let Some(msg) = payload.get("message") {
                    if let Some(id) = msg.get("id").and_then(Value::as_str) {
                        self.message_id = Some(id.to_owned());
                    }
                    if let Some(usage) = msg.get("usage") {
                        self.usage.merge(usage);
                    }
                }
            }
            "content_block_start" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(block) = payload.get("content_block") else {
                    return Ok(());
                };
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        let initial = block.get("text").and_then(Value::as_str).unwrap_or("");
                        if !initial.is_empty() {
                            self.pending
                                .push_back(Ok(ModelStreamEvent::TextDelta(initial.to_owned())));
                        }
                        self.blocks
                            .insert(index, BlockBuilder::Text(initial.to_owned()));
                    }
                    "thinking" => {
                        let initial = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let sig = block
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !initial.is_empty() {
                            self.pending.push_back(Ok(ModelStreamEvent::ReasoningDelta(
                                initial.to_owned(),
                            )));
                        }
                        self.blocks.insert(
                            index,
                            BlockBuilder::Thinking {
                                text: initial.to_owned(),
                                signature: sig.to_owned(),
                            },
                        );
                    }
                    "redacted_thinking" => {
                        let data = block
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        self.blocks.insert(index, BlockBuilder::Redacted(data));
                    }
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ModelError::Protocol("stream tool_use block missing id".into())
                            })?
                            .to_owned();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ModelError::Protocol("stream tool_use block missing name".into())
                            })?
                            .to_owned();
                        let initial_input = block
                            .get("input")
                            .filter(|v| v.is_object() && !v.as_object().is_some_and(|m| m.is_empty()))
                            .cloned();
                        self.blocks.insert(
                            index,
                            BlockBuilder::ToolUse {
                                id,
                                name,
                                partial_json: String::new(),
                                initial_input,
                            },
                        );
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(delta) = payload.get("delta") else {
                    return Ok(());
                };
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            if let Some(BlockBuilder::Text(buf)) = self.blocks.get_mut(&index) {
                                buf.push_str(text);
                            }
                            if !text.is_empty() {
                                self.pending
                                    .push_back(Ok(ModelStreamEvent::TextDelta(text.to_owned())));
                            }
                        }
                    }
                    "thinking_delta" => {
                        if let Some(thinking) = delta.get("thinking").and_then(Value::as_str) {
                            if let Some(BlockBuilder::Thinking { text, .. }) =
                                self.blocks.get_mut(&index)
                            {
                                text.push_str(thinking);
                            }
                            if !thinking.is_empty() {
                                self.pending.push_back(Ok(ModelStreamEvent::ReasoningDelta(
                                    thinking.to_owned(),
                                )));
                            }
                        }
                    }
                    "signature_delta" => {
                        if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                            if let Some(BlockBuilder::Thinking { signature, .. }) =
                                self.blocks.get_mut(&index)
                            {
                                signature.push_str(sig);
                            }
                        }
                    }
                    "input_json_delta" => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            if let Some(BlockBuilder::ToolUse { partial_json, .. }) =
                                self.blocks.get_mut(&index)
                            {
                                partial_json.push_str(partial);
                            }
                            self.pending.push_back(Ok(ModelStreamEvent::ToolCallDelta));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(builder) = self.blocks.remove(&index) {
                    self.finalize_block(builder)?;
                }
            }
            "message_delta" => {
                if let Some(reason) = payload
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(usage) = payload.get("usage") {
                    self.usage.merge(usage);
                }
            }
            "message_stop" => {
                let open = std::mem::take(&mut self.blocks);
                for (_, builder) in open {
                    self.finalize_block(builder)?;
                }
                self.emit_completed();
            }
            "error" => {
                let msg = payload
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic SSE stream error");
                return Err(ModelError::Stream(msg.to_owned()));
            }
            _ => {}
        }
        Ok(())
    }

    fn finalize_block(&mut self, builder: BlockBuilder) -> Result<(), ModelError> {
        match builder {
            BlockBuilder::Text(text) => {
                self.completed_blocks.push(AssistantContent::Text { text });
            }
            BlockBuilder::Thinking { text, signature } => {
                self.completed_blocks.push(AssistantContent::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    text: Some(text),
                    signature: (!signature.is_empty()).then_some(signature),
                    encrypted: None,
                    provider_kind: Some(ReasoningProviderKind::AnthropicThinking),
                });
            }
            BlockBuilder::Redacted(data) => {
                self.completed_blocks.push(AssistantContent::Reasoning {
                    id: None,
                    summary: Vec::new(),
                    text: None,
                    signature: None,
                    encrypted: Some(data),
                    provider_kind: Some(ReasoningProviderKind::AnthropicRedacted),
                });
            }
            BlockBuilder::ToolUse {
                id,
                name,
                partial_json,
                initial_input,
            } => {
                let arguments = if !partial_json.trim().is_empty() {
                    serde_json::from_str(&partial_json).map_err(|error| {
                        ModelError::Protocol(format!(
                            "invalid JSON arguments for tool '{name}': {error}"
                        ))
                    })?
                } else {
                    initial_input.unwrap_or_else(|| json!({}))
                };
                let tc = ModelToolCall::new(id, name, arguments);
                self.pending
                    .push_back(Ok(ModelStreamEvent::ToolCall(tc.clone())));
                self.completed_blocks.push(AssistantContent::ToolCall(tc));
            }
        }
        Ok(())
    }

    fn emit_completed(&mut self) {
        if self.completed_emitted {
            return;
        }
        self.completed_emitted = true;
        let has_tool_calls = self
            .completed_blocks
            .iter()
            .any(|c| matches!(c, AssistantContent::ToolCall(_)));
        let stop_reason = map_stop_reason(self.stop_reason.as_deref(), has_tool_calls);
        let usage = std::mem::take(&mut self.usage).into_token_usage();
        self.pending
            .push_back(Ok(ModelStreamEvent::Completed(ModelResponse {
                message_id: self.message_id.take(),
                content: std::mem::take(&mut self.completed_blocks),
                stop_reason,
                usage,
            })));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xhigh_reserves_room_for_the_visible_answer() {
        assert_eq!(thinking_budget(ReasoningEffort::XHigh, 32_768), Some(24_576));
        assert_eq!(thinking_budget(ReasoningEffort::XHigh, 8_192), Some(7_168));
    }
    use miumiu_core::model::ModelToolDefinition;

    #[test]
    fn endpoint_normalization_and_body_construction_handle_cache_thinking_and_merges() {
        assert_eq!(
            normalize_endpoint(None),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_endpoint(Some("https://proxy.example/")),
            "https://proxy.example/v1/messages"
        );
        assert_eq!(
            normalize_endpoint(Some("https://proxy.example/v1/")),
            "https://proxy.example/v1/messages"
        );
        assert_eq!(
            normalize_endpoint(Some("https://proxy.example/v1/messages")),
            "https://proxy.example/v1/messages"
        );

        let model = AnthropicModel::new(None, "k".into(), "claude-sonnet-4-5".into(), None).unwrap();
        let req = ModelRequest {
            cache_scope: None,
            history_len: 3,
            model: "claude-sonnet-4-5".into(),
            system: Some("sys".into()),
            messages: vec![
                ModelMessage::user("first"),
                ModelMessage::Assistant {
                    id: None,
                    content: vec![
                        AssistantContent::Reasoning {
                            id: None,
                            summary: vec![],
                            text: Some("chain".into()),
                            signature: Some("sig_ok".into()),
                            encrypted: None,
                            provider_kind: Some(ReasoningProviderKind::AnthropicThinking),
                        },
                        AssistantContent::Reasoning {
                            id: Some("rs_other".into()),
                            summary: vec!["foreign".into()],
                            text: None,
                            signature: None,
                            encrypted: Some("enc".into()),
                            provider_kind: Some(ReasoningProviderKind::OpenAiResponses),
                        },
                        AssistantContent::ToolCall(ModelToolCall::new(
                            "toolu_1",
                            "read",
                            json!({"path":"a"}),
                        )),
                    ],
                },
                ModelMessage::User {
                    content: vec![UserContent::tool_result("toolu_1", None, "done", false)],
                },
                ModelMessage::user("steering follow-up"),
            ],
            tools: vec![ModelToolDefinition {
                name: "read".into(),
                description: "read file".into(),
                parameters: json!({"type":"object"}),
            }],
            max_tokens: Some(8_192),
            temperature: Some(0.5),
            reasoning_effort: Some(ReasoningEffort::High),
            model_output_limit: Some(8_192),
            supports_reasoning: true,
        };

        let body = model.build_body(&req, true).unwrap();
        assert_eq!(body["thinking"], json!({"type":"enabled","budget_tokens":7_168}));
        assert!(body.get("temperature").is_none());
        assert_eq!(body["system"][0]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
        assert!(body["tools"][0].get("cache_control").is_none());
        assert!(body.get("cache_control").is_none());
        // Consecutive user messages (tool_result + steering) are merged into 1 message.
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[1]["content"][0]["type"], "thinking");
        assert_eq!(msgs[1]["content"][0]["signature"], "sig_ok");
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[2]["content"][0]["cache_control"], json!({"type":"ephemeral"}));
        assert_eq!(msgs[2]["content"][1]["cache_control"], json!({"type":"ephemeral"}));
        let mut first = req;
        first.system = None;
        first.messages.truncate(1);
        first.history_len = 0;
        let body = model.build_body(&first, true).unwrap();
        assert_eq!(body["tools"][0]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], json!({"type":"ephemeral"}));
    }

    #[tokio::test]
    async fn complete_parses_usage_cache_and_native_stop_reasons() {
        let mut server = mockito::Server::new_async().await;
        let endpoint = server
            .mock("POST", "/v1/messages")
            .match_header("x-api-key", "sk-ant-test")
            .match_header("anthropic-version", "2023-06-01")
            .match_header("x-session-id", "sess-42")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "msg_123",
                    "type": "message",
                    "role": "assistant",
                    "stop_reason": "max_tokens",
                    "content": [
                        { "type": "thinking", "thinking": "step 1", "signature": "sig_1" },
                        { "type": "text", "text": "partial reply" }
                    ],
                    "usage": {
                        "input_tokens": 10,
                        "cache_read_input_tokens": 0,
                        "cache_creation_input_tokens": 5,
                        "output_tokens": 20
                    }
                })
                .to_string(),
            )
            .create_async()
            .await;

        let model = AnthropicModel::new(
            Some(&server.url()),
            "sk-ant-test".into(),
            "claude-sonnet-4-5".into(),
            Some("sess-42".into()),
        )
        .unwrap();
        let resp = model
            .complete(ModelRequest {
                cache_scope: None,
                history_len: 0,
                model: "claude-sonnet-4-5".into(),
                system: None,
                messages: vec![ModelMessage::user("hello")],
                tools: vec![],
                max_tokens: Some(256),
                temperature: None,
                reasoning_effort: None,
                model_output_limit: None,
                supports_reasoning: false,
            })
            .await
            .unwrap();

        endpoint.assert_async().await;
        assert_eq!(resp.stop_reason, StopReason::Length);
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                input_tokens: 15,
                output_tokens: 20,
                total_tokens: 35,
                cached_input_tokens: Some(0),
                cache_write_tokens: Some(5),
                reasoning_tokens: None,
            })
        );
        assert!(matches!(
            &resp.content[0],
            AssistantContent::Reasoning {
                signature: Some(s),
                provider_kind: Some(ReasoningProviderKind::AnthropicThinking),
                ..
            } if s == "sig_1"
        ));
    }

    #[tokio::test]
    async fn stream_assembles_thinking_tool_use_and_cache_usage() {
        let mut server = mockito::Server::new_async().await;
        let sse = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"msg_s1","usage":{"input_tokens":4,"cache_read_input_tokens":8,"output_tokens":1}}}"#,
            "\n\n",
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"deep "}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_xyz"}}"#,
            "\n\n",
            "event: content_block_stop\n",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "\n\n",
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_9","name":"echo","input":{}}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"x\":"}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"42}"}}"#,
            "\n\n",
            "event: content_block_stop\n",
            r#"data: {"type":"content_block_stop","index":1}"#,
            "\n\n",
            "event: message_delta\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":15}}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        );

        let endpoint = server
            .mock("POST", "/v1/messages")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(sse)
            .create_async()
            .await;

        let model = AnthropicModel::new(
            Some(&server.url()),
            "sk-ant-test".into(),
            "claude-sonnet-4-5".into(),
            None,
        )
        .unwrap();
        let mut stream = model
            .stream(ModelRequest {
                cache_scope: None,
                history_len: 0,
                model: "claude-sonnet-4-5".into(),
                system: None,
                messages: vec![ModelMessage::user("hi")],
                tools: vec![],
                max_tokens: None,
                temperature: None,
                reasoning_effort: None,
                model_output_limit: None,
                supports_reasoning: false,
            })
            .await
            .unwrap();

        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.unwrap());
        }
        endpoint.assert_async().await;

        assert!(events
            .iter()
            .any(|e| matches!(e, ModelStreamEvent::ReasoningDelta(d) if d == "deep ")));
        let Some(ModelStreamEvent::Completed(resp)) = events.last() else {
            panic!("expected Completed event");
        };
        assert_eq!(resp.stop_reason, StopReason::ToolCalls);
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                input_tokens: 12,
                output_tokens: 15,
                total_tokens: 27,
                cached_input_tokens: Some(8),
                cache_write_tokens: None,
                reasoning_tokens: None,
            })
        );
        assert_eq!(
            resp.content[1],
            AssistantContent::ToolCall(ModelToolCall::new("toolu_9", "echo", json!({"x": 42})))
        );
    }

    #[tokio::test]
    async fn refusal_stop_reason_and_transient_429_529_errors_map_cleanly() {
        let mut server = mockito::Server::new_async().await;
        let refusal_mock = server
            .mock("POST", "/v1/messages")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "msg_ref",
                    "type": "message",
                    "role": "assistant",
                    "stop_reason": "refusal",
                    "content": [{ "type": "text", "text": "cannot comply" }]
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let rate_limit_mock = server
            .mock("POST", "/v1/messages")
            .with_status(429)
            .with_header("retry-after", "2")
            .with_body(r#"{"error":{"message":"rate limited"}}"#)
            .expect(1)
            .create_async()
            .await;
        let overloaded_mock = server
            .mock("POST", "/v1/messages")
            .with_status(529)
            .with_body(r#"{"error":{"message":"overloaded"}}"#)
            .expect(1)
            .create_async()
            .await;

        let model = AnthropicModel::new(
            Some(&server.url()),
            "sk-ant-test".into(),
            "claude-sonnet-4-5".into(),
            None,
        )
        .unwrap();
        let req = ModelRequest {
            cache_scope: None,
            history_len: 0,
            model: "claude-sonnet-4-5".into(),
            system: None,
            messages: vec![ModelMessage::user("hi")],
            tools: vec![],
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            model_output_limit: None,
            supports_reasoning: false,
        };

        let resp = model.complete(req.clone()).await.unwrap();
        assert_eq!(resp.stop_reason, StopReason::ContentFilter);

        let err_429 = model.complete(req.clone()).await.unwrap_err();
        assert!(err_429.is_transient());
        assert_eq!(err_429.retry_after_ms(), Some(2_000));

        let err_529 = model.complete(req).await.unwrap_err();
        assert!(err_529.is_transient());
        assert_eq!(err_529.retry_after_ms(), None);

        refusal_mock.assert_async().await;
        rate_limit_mock.assert_async().await;
        overloaded_mock.assert_async().await;
    }
}
