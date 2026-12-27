//! Native OpenAI Responses API & ChatGPT Codex subscription client
//! (`POST {base_url}/responses`).

use std::collections::{BTreeMap, HashMap};

use futures::StreamExt;
use miumiu_contracts::llm::{ReasoningEffort, StopReason, TokenUsage};
use miumiu_contracts::model::{
    AssistantContent, ModelClient, ModelError, ModelMessage, ModelRequest, ModelResponse,
    ModelStream, ModelStreamEvent, ModelToolCall, ReasoningProviderKind, ToolResultContent,
    UserContent,
};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{json, Map, Value};

use super::sse::{build_http_client, check_http_status, resolve_image_base64, sse_events};

const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const CODEX_DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

#[derive(Debug, Clone, PartialEq)]
pub struct ResponsesToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub strict: bool,
}

impl ResponsesToolDefinition {
    pub fn function(
        name: impl Into<String>,
        description: impl Into<String>,
        mut parameters: Value,
    ) -> Self {
        normalize_object_schema(&mut parameters);
        parameters.sort_all_objects();
        let strict = is_strict_schema(&parameters);
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            strict,
        }
    }
}

fn normalize_object_schema(node: &mut Value) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    let is_object = obj.get("type").and_then(Value::as_str) == Some("object")
        || obj.contains_key("properties");
    if is_object && !obj.contains_key("additionalProperties") {
        obj.insert("additionalProperties".into(), Value::Bool(false));
    }
    if let Some(Value::Object(props)) = obj.get_mut("properties") {
        for value in props.values_mut() {
            normalize_object_schema(value);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = obj.get_mut(key) {
            if child.is_object() {
                normalize_object_schema(child);
            }
        }
    }
    for key in ["prefixItems", "anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(items)) = obj.get_mut(key) {
            for item in items {
                normalize_object_schema(item);
            }
        }
    }
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = obj.get_mut(key) {
            for item in defs.values_mut() {
                normalize_object_schema(item);
            }
        }
    }
}

fn is_strict_schema(root: &Value) -> bool {
    let Some(obj) = root.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return false;
    }
    if obj.contains_key("anyOf") || obj.contains_key("oneOf") || obj.contains_key("allOf") {
        return false;
    }
    for defs_key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = obj.get(defs_key) {
            if !defs.values().all(check_strict_node) {
                return false;
            }
        }
    }
    check_strict_node(root)
}

fn check_strict_node(node: &Value) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };
    for branch_key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(branches)) = obj.get(branch_key) {
            if !branches.iter().all(check_strict_node) {
                return false;
            }
        }
    }
    if obj.get("type").and_then(Value::as_str) == Some("array") {
        if let Some(items) = obj.get("items") {
            if !check_strict_node(items) {
                return false;
            }
        }
        if let Some(Value::Array(prefix)) = obj.get("prefixItems") {
            if !prefix.iter().all(check_strict_node) {
                return false;
            }
        }
    }
    let is_object = obj.get("type").and_then(Value::as_str) == Some("object")
        || obj.contains_key("properties");
    if is_object {
        if obj.get("additionalProperties") != Some(&Value::Bool(false)) {
            return false;
        }
        let Some(Value::Object(props)) = obj.get("properties") else {
            return false;
        };
        let required: Vec<&str> = obj
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !props.keys().all(|k| required.contains(&k.as_str())) {
            return false;
        }
        if !props.values().all(check_strict_node) {
            return false;
        }
    }
    true
}

#[derive(Clone)]
pub struct OpenAiResponsesModel {
    client: reqwest::Client,
    endpoint: String,
    bearer_token: String,
    model_id: String,
    session_id: Option<String>,
    account_id: Option<String>,
    codex_mode: bool,
}

impl OpenAiResponsesModel {
    pub fn openai(
        base_url: Option<&str>,
        api_key: String,
        model_id: String,
        session_id: Option<String>,
    ) -> Result<Self, ModelError> {
        Ok(Self {
            client: build_http_client()?,
            endpoint: normalize_endpoint(base_url, OPENAI_DEFAULT_BASE_URL),
            bearer_token: api_key,
            model_id,
            session_id: session_id
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty()),
            account_id: None,
            codex_mode: false,
        })
    }

    pub fn codex(
        base_url: Option<&str>,
        access_token: String,
        account_id: Option<String>,
        model_id: String,
    ) -> Result<Self, ModelError> {
        Ok(Self {
            client: build_http_client()?,
            endpoint: normalize_endpoint(base_url, CODEX_DEFAULT_BASE_URL),
            bearer_token: access_token,
            model_id,
            session_id: None,
            account_id: account_id
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty()),
            codex_mode: true,
        })
    }

    fn headers(&self, body: &Value) -> Result<HeaderMap, ModelError> {
        let mut headers = HeaderMap::new();
        let auth = HeaderValue::from_str(&format!("Bearer {}", self.bearer_token)).map_err(|error| {
            ModelError::InvalidRequest(format!("invalid Bearer token header: {error}"))
        })?;
        headers.insert(reqwest::header::AUTHORIZATION, auth);
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let session_id = if self.codex_mode {
            body.get("prompt_cache_key").and_then(Value::as_str)
        } else {
            self.session_id.as_deref()
        };
        if let Some(session_id) = session_id {
            let value = HeaderValue::from_str(session_id).map_err(|error| {
                ModelError::InvalidRequest(format!("invalid x-session-id value: {error}"))
            })?;
            headers.insert("x-session-id", value);
        }
        if self.codex_mode {
            headers.insert("originator", HeaderValue::from_static("miumiu"));
            let ua = format!("miumiu/{}", env!("CARGO_PKG_VERSION"));
            let ua_val = HeaderValue::from_str(&ua).map_err(|error| {
                ModelError::InvalidRequest(format!("invalid User-Agent header: {error}"))
            })?;
            headers.insert(reqwest::header::USER_AGENT, ua_val);
            if let Some(account_id) = &self.account_id {
                let value = HeaderValue::from_str(account_id).map_err(|error| {
                    ModelError::InvalidRequest(format!("invalid chatgpt-account-id value: {error}"))
                })?;
                headers.insert("chatgpt-account-id", value);
            }
        }
        Ok(headers)
    }

    pub(super) fn build_body(&self, request: &ModelRequest, stream: bool) -> Result<Value, ModelError> {
        let model = if request.model.trim().is_empty() {
            &self.model_id
        } else {
            request.model.as_str()
        };

        let mut instruction_parts = Vec::new();
        if let Some(system) = request
            .system
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            instruction_parts.push(system.to_owned());
        }
        for message in &request.messages {
            if let ModelMessage::System { content } = message {
                if !content.trim().is_empty() {
                    instruction_parts.push(content.clone());
                }
            }
        }
        let instructions = instruction_parts.join("\n\n");

        let mut input = Vec::new();
        for message in &request.messages {
            match message {
                ModelMessage::System { .. } => {}
                ModelMessage::User { content } => {
                    append_user_items(&mut input, content)?;
                }
                ModelMessage::Assistant { content, .. } => {
                    append_assistant_items(&mut input, content)?;
                }
            }
        }

        let mut body = Map::new();
        body.insert("model".into(), json!(model));
        body.insert("input".into(), Value::Array(input));
        body.insert("store".into(), Value::Bool(false));
        body.insert("stream".into(), Value::Bool(stream || self.codex_mode));

        if self.codex_mode || !instructions.is_empty() {
            body.insert("instructions".into(), Value::String(instructions));
        }

        let reasoning_wire = if request.supports_reasoning {
            request.reasoning_effort.map(|effort| match effort {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "high",
            })
        } else {
            None
        };

        if let Some(effort) = reasoning_wire {
            body.insert("reasoning".into(), json!({ "effort": effort }));
            body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        }

        if !self.codex_mode {
            if let Some(max_tokens) = request.max_tokens {
                body.insert("max_output_tokens".into(), json!(max_tokens));
            }
            if reasoning_wire.is_none() {
                if let Some(temperature) = request.temperature {
                    body.insert("temperature".into(), json!(temperature));
                }
            }
        }

        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    let def = ResponsesToolDefinition::function(
                        &tool.name,
                        &tool.description,
                        tool.parameters.clone(),
                    );
                    json!({
                        "type": "function",
                        "name": def.name,
                        "description": def.description,
                        "parameters": def.parameters,
                        "strict": def.strict,
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }

        if let Some(scope) = request.cache_scope {
            self.apply_prompt_cache(&mut body, model, &scope)?;
        }
        Ok(Value::Object(body))
    }

    fn apply_prompt_cache(
        &self,
        body: &mut Map<String, Value>,
        model: &str,
        scope: &[u8; 32],
    ) -> Result<(), ModelError> {
        // A custom Responses endpoint may reject OpenAI-specific fields.
        let base = if self.codex_mode { CODEX_DEFAULT_BASE_URL } else { OPENAI_DEFAULT_BASE_URL };
        if self.endpoint != normalize_endpoint(None, base) {
            return Ok(());
        }
        // A Codex token rotates independently of the account. For an API key
        // there is no account id, so partition by credential without storing it.
        let account = self.account_id.as_deref().unwrap_or(&self.bearer_token);
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"miumiu.cache.v1");
        hasher.update(blake3::hash(account.as_bytes()).as_bytes());
        hasher.update(scope);
        serde_json::to_writer(&mut hasher, &(
            base, model, body.get("instructions"), body.get("tools"), body.get("reasoning"),
        )).map_err(|error| ModelError::InvalidRequest(error.to_string()))?;
        let key = hasher.finalize().to_hex();
        body.insert("prompt_cache_key".into(), json!(&key[..32]));
        if !self.codex_mode {
            set_retention(body, model);
        }
        Ok(())
    }
}

// Only opt in on supported models. In particular a compatible model with
// a similar name does not imply support for extended retention.
fn set_retention(body: &mut Map<String, Value>, model: &str) {
    match model {
        "gpt-4.1" | "gpt-5" | "gpt-5-codex" | "gpt-5.1" | "gpt-5.1-codex"
        | "gpt-5.1-codex-mini" | "gpt-5.1-codex-max" | "gpt-5.1-chat-latest"
        | "gpt-5.2" | "gpt-5.4" | "gpt-5.5" | "gpt-5.5-pro" => {
            body.insert("prompt_cache_retention".into(), json!("24h"));
        }
        "gpt-5.6" | "gpt-5.6-pro" | "gpt-6.1-sol" | "gpt-6.1-terra"
        | "gpt-6.2-sol" | "gpt-6.2-astra" | "gpt-6.3-astra" => {
            body.insert("prompt_cache_options".into(), json!({"mode":"implicit","ttl":"12h"}));
        }
        _ => {}
    }
}

#[async_trait::async_trait]
impl ModelClient for OpenAiResponsesModel {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        if self.codex_mode {
            let mut stream = self.stream(request).await?;
            while let Some(item) = stream.next().await {
                if let ModelStreamEvent::Completed(response) = item? {
                    return Ok(response);
                }
            }
            return Err(ModelError::Stream(
                "Codex Responses stream ended without a completed response".into(),
            ));
        }

        let body = self.build_body(&request, false)?;
        let headers = self.headers(&body)?;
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
            .map_err(|error| ModelError::Protocol(format!("invalid Responses JSON: {error}")))?;
        parse_responses_object(&payload, None)
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
        let body = self.build_body(&request, true)?;
        let headers = self.headers(&body)?;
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
        let state = ResponsesStreamState {
            events: raw_events,
            pending: std::collections::VecDeque::new(),
            items: BTreeMap::new(),
            id_to_index: HashMap::new(),
            fallback_text: String::new(),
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
                        if let Err(error) = state.handle_sse(&sse.data) {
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
                            return Some((
                                Err(ModelError::Stream(
                                    "OpenAI Responses stream closed before completion".into(),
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

fn normalize_endpoint(base_url: Option<&str>, default_base: &str) -> String {
    let base = base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_base)
        .trim_end_matches('/');
    if base.ends_with("/responses") {
        base.to_owned()
    } else {
        format!("{base}/responses")
    }
}

fn append_user_items(input: &mut Vec<Value>, content: &[UserContent]) -> Result<(), ModelError> {
    let mut parts = Vec::new();
    let flush_parts = |parts: &mut Vec<Value>, input: &mut Vec<Value>| {
        if !parts.is_empty() {
            input.push(json!({
                "type": "message",
                "role": "user",
                "content": std::mem::take(parts),
            }));
        }
    };

    for item in content {
        match item {
            UserContent::Text { text } => {
                parts.push(json!({ "type": "input_text", "text": text }));
            }
            UserContent::Image { source } => {
                let (mime, b64) = resolve_image_base64(source)?;
                parts.push(json!({
                    "type": "input_image",
                    "image_url": format!("data:{mime};base64,{b64}"),
                }));
            }
            UserContent::ToolResult {
                id,
                call_id,
                content,
                ..
            } => {
                flush_parts(&mut parts, input);
                let call_id = call_id.as_deref().unwrap_or(id);
                let has_image = content
                    .iter()
                    .any(|part| matches!(part, ToolResultContent::Image { .. }));
                let output = if has_image {
                    let mut out_parts = Vec::with_capacity(content.len());
                    for part in content {
                        match part {
                            ToolResultContent::Text { text } => {
                                out_parts.push(json!({ "type": "input_text", "text": text }));
                            }
                            ToolResultContent::Image { source } => {
                                let (mime, b64) = resolve_image_base64(source)?;
                                out_parts.push(json!({
                                    "type": "input_image",
                                    "image_url": format!("data:{mime};base64,{b64}"),
                                }));
                            }
                        }
                    }
                    Value::Array(out_parts)
                } else {
                    let joined = content
                        .iter()
                        .filter_map(|part| match part {
                            ToolResultContent::Text { text } => Some(text.as_str()),
                            ToolResultContent::Image { .. } => None,
                        })
                        .collect::<Vec<_>>()
                        .join("");
                    Value::String(joined)
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
        }
    }
    flush_parts(&mut parts, input);
    Ok(())
}

fn append_assistant_items(
    input: &mut Vec<Value>,
    content: &[AssistantContent],
) -> Result<(), ModelError> {
    for item in content {
        match item {
            AssistantContent::Reasoning {
                id,
                summary,
                encrypted,
                provider_kind,
                ..
            } => {
                if *provider_kind == Some(ReasoningProviderKind::OpenAiResponses) {
                    if let Some(encrypted_content) = encrypted {
                        let summary_arr: Vec<Value> = summary
                            .iter()
                            .map(|text| json!({ "type": "summary_text", "text": text }))
                            .collect();
                        let mut obj = json!({
                            "type": "reasoning",
                            "summary": summary_arr,
                            "encrypted_content": encrypted_content,
                        });
                        if let Some(id) = id {
                            obj["id"] = Value::String(id.clone());
                        }
                        input.push(obj);
                    }
                }
            }
            AssistantContent::Text { text } => {
                if !text.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{ "type": "output_text", "text": text }],
                    }));
                }
            }
            AssistantContent::ToolCall(tc) => {
                let args = match &tc.arguments {
                    Value::String(raw) => raw.clone(),
                    other => serde_json::to_string(other).map_err(|error| {
                        ModelError::InvalidRequest(format!("invalid tool arguments: {error}"))
                    })?,
                };
                let mut obj = json!({
                    "type": "function_call",
                    "call_id": tc.correlation_id(),
                    "name": tc.name,
                    "arguments": args,
                });
                if tc.id.starts_with("fc_") && tc.call_id.is_some() {
                    obj["id"] = Value::String(tc.id.clone());
                }
                input.push(obj);
            }
        }
    }
    Ok(())
}

fn parse_arguments_json(value: Option<&Value>) -> Result<Value, ModelError> {
    match value {
        None | Some(Value::Null) => Ok(json!({})),
        Some(Value::String(raw)) => {
            if raw.trim().is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str(raw).map_err(|error| {
                    ModelError::Protocol(format!("invalid Responses function arguments JSON: {error}"))
                })
            }
        }
        Some(other) => Ok(other.clone()),
    }
}

fn parse_output_item(item: &Value) -> Result<(Vec<AssistantContent>, bool), ModelError> {
    let mut out = Vec::new();
    let mut saw_refusal = false;
    match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "message" => {
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    match part.get("type").and_then(Value::as_str).unwrap_or("") {
                        "output_text" => {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                out.push(AssistantContent::Text {
                                    text: text.to_owned(),
                                });
                            }
                        }
                        "refusal" => {
                            saw_refusal = true;
                            if let Some(refusal) = part.get("refusal").and_then(Value::as_str) {
                                if !refusal.is_empty() {
                                    out.push(AssistantContent::Text {
                                        text: refusal.to_owned(),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        "function_call" => {
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| call_id.clone())
                .ok_or_else(|| {
                    ModelError::Protocol("Responses function_call missing id and call_id".into())
                })?;
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| ModelError::Protocol("Responses function_call missing name".into()))?
                .to_owned();
            let arguments = parse_arguments_json(item.get("arguments"))?;
            let mut tc = ModelToolCall::new(id, name, arguments);
            if let Some(cid) = call_id {
                tc = tc.with_call_id(cid);
            }
            out.push(AssistantContent::ToolCall(tc));
        }
        "reasoning" => {
            let id = item.get("id").and_then(Value::as_str).map(str::to_owned);
            let summary = item
                .get("summary")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| s.get("text").and_then(Value::as_str).map(str::to_owned))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let text = item
                .get("content")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .filter(|s| !s.is_empty());
            let encrypted = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .map(str::to_owned);
            out.push(AssistantContent::Reasoning {
                id,
                summary,
                text,
                signature: None,
                encrypted,
                provider_kind: Some(ReasoningProviderKind::OpenAiResponses),
            });
        }
        _ => {}
    }
    Ok((out, saw_refusal))
}

fn parse_responses_object(
    resp: &Value,
    streamed_fallback: Option<Vec<AssistantContent>>,
) -> Result<ModelResponse, ModelError> {
    let message_id = resp.get("id").and_then(Value::as_str).map(str::to_owned);
    let mut content = Vec::new();
    let mut saw_refusal = false;

    if let Some(output) = resp.get("output").and_then(Value::as_array) {
        for item in output {
            let (parsed, refusal) = parse_output_item(item)?;
            saw_refusal |= refusal;
            content.extend(parsed);
        }
    }
    if content.is_empty() {
        if let Some(fallback) = streamed_fallback {
            content = fallback;
        }
    }

    let has_tool_calls = content
        .iter()
        .any(|c| matches!(c, AssistantContent::ToolCall(_)));
    let status = resp.get("status").and_then(Value::as_str);
    let stop_reason = if has_tool_calls {
        StopReason::ToolCalls
    } else if saw_refusal {
        StopReason::ContentFilter
    } else if status == Some("incomplete") {
        match resp
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
        {
            Some("max_output_tokens") | None => StopReason::Length,
            Some("content_filter") => StopReason::ContentFilter,
            Some(other) => StopReason::Other(other.to_owned()),
        }
    } else if status.is_none() || status == Some("completed") {
        StopReason::Stop
    } else {
        StopReason::Other(status.unwrap_or("unknown").to_owned())
    };

    let usage = resp
        .get("usage")
        .filter(|u| !u.is_null())
        .map(TokenUsage::from_openai_responses_usage);

    Ok(ModelResponse {
        message_id,
        content,
        stop_reason,
        usage,
    })
}

enum PartialItem {
    Message {
        text: String,
    },
    FunctionCall {
        id: String,
        call_id: Option<String>,
        name: String,
        arguments: String,
    },
    Reasoning {
        id: Option<String>,
        summary: String,
        text: String,
    },
    Done(Vec<AssistantContent>),
}

struct ResponsesStreamState {
    events: std::pin::Pin<
        Box<dyn futures::Stream<Item = Result<super::sse::SseEvent, ModelError>> + Send>,
    >,
    pending: std::collections::VecDeque<Result<ModelStreamEvent, ModelError>>,
    items: BTreeMap<usize, PartialItem>,
    id_to_index: HashMap<String, usize>,
    fallback_text: String,
    completed_emitted: bool,
    done: bool,
}

impl ResponsesStreamState {
    fn resolve_index(&self, payload: &Value) -> usize {
        if let Some(idx) = payload.get("output_index").and_then(Value::as_u64) {
            return idx as usize;
        }
        if let Some(item_id) = payload.get("item_id").and_then(Value::as_str) {
            if let Some(&idx) = self.id_to_index.get(item_id) {
                return idx;
            }
        }
        0
    }

    fn handle_sse(&mut self, data: &str) -> Result<(), ModelError> {
        let payload: Value = serde_json::from_str(data)
            .map_err(|error| ModelError::Protocol(format!("invalid Responses SSE JSON: {error}")))?;
        let event_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "response.created" | "response.in_progress" => {}
            "response.output_item.added" => {
                let index = self.resolve_index(&payload);
                let Some(item) = payload.get("item") else {
                    return Ok(());
                };
                if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                    self.id_to_index.insert(item_id.to_owned(), index);
                }
                match item.get("type").and_then(Value::as_str).unwrap_or("") {
                    "message" => {
                        self.items
                            .entry(index)
                            .or_insert_with(|| PartialItem::Message {
                                text: String::new(),
                            });
                    }
                    "function_call" => {
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| call_id.clone())
                            .unwrap_or_default();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let arguments = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        self.items.insert(
                            index,
                            PartialItem::FunctionCall {
                                id,
                                call_id,
                                name,
                                arguments,
                            },
                        );
                    }
                    "reasoning" => {
                        let id = item.get("id").and_then(Value::as_str).map(str::to_owned);
                        self.items.insert(
                            index,
                            PartialItem::Reasoning {
                                id,
                                summary: String::new(),
                                text: String::new(),
                            },
                        );
                    }
                    _ => {}
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                    if payload.get("output_index").is_some() || payload.get("item_id").is_some() {
                        let index = self.resolve_index(&payload);
                        let entry = self
                            .items
                            .entry(index)
                            .or_insert_with(|| PartialItem::Message {
                                text: String::new(),
                            });
                        if let PartialItem::Message { text } = entry {
                            text.push_str(delta);
                        }
                    } else {
                        self.fallback_text.push_str(delta);
                    }
                    if !delta.is_empty() {
                        self.pending
                            .push_back(Ok(ModelStreamEvent::TextDelta(delta.to_owned())));
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                    let index = self.resolve_index(&payload);
                    if let Some(PartialItem::Reasoning { summary, .. }) = self.items.get_mut(&index)
                    {
                        summary.push_str(delta);
                    }
                    if !delta.is_empty() {
                        self.pending
                            .push_back(Ok(ModelStreamEvent::ReasoningDelta(delta.to_owned())));
                    }
                }
            }
            "response.reasoning_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                    let index = self.resolve_index(&payload);
                    if let Some(PartialItem::Reasoning { text, .. }) = self.items.get_mut(&index) {
                        text.push_str(delta);
                    }
                    if !delta.is_empty() {
                        self.pending
                            .push_back(Ok(ModelStreamEvent::ReasoningDelta(delta.to_owned())));
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                    let index = self.resolve_index(&payload);
                    if let Some(PartialItem::FunctionCall { arguments, .. }) =
                        self.items.get_mut(&index)
                    {
                        arguments.push_str(delta);
                    }
                    self.pending.push_back(Ok(ModelStreamEvent::ToolCallDelta));
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(full) = payload.get("arguments").and_then(Value::as_str) {
                    let index = self.resolve_index(&payload);
                    if let Some(PartialItem::FunctionCall { arguments, .. }) =
                        self.items.get_mut(&index)
                    {
                        *arguments = full.to_owned();
                    }
                }
            }
            "response.output_item.done" => {
                let index = self.resolve_index(&payload);
                if let Some(item) = payload.get("item") {
                    let (parsed, _) = parse_output_item(item)?;
                    for block in &parsed {
                        if let AssistantContent::ToolCall(tc) = block {
                            self.pending
                                .push_back(Ok(ModelStreamEvent::ToolCall(tc.clone())));
                        }
                    }
                    if !parsed.is_empty() {
                        self.items.insert(index, PartialItem::Done(parsed));
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                let fallback = self.drain_fallback()?;
                let resp_val = payload.get("response").ok_or_else(|| {
                    ModelError::Protocol("Responses terminal event missing response field".into())
                })?;
                let response = parse_responses_object(resp_val, Some(fallback))?;
                self.completed_emitted = true;
                self.pending
                    .push_back(Ok(ModelStreamEvent::Completed(response)));
            }
            "response.failed" => {
                let msg = payload
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("OpenAI Responses stream failed");
                return Err(ModelError::Stream(msg.to_owned()));
            }
            "error" => {
                let msg = payload
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("message").and_then(Value::as_str))
                    .unwrap_or("OpenAI Responses SSE error");
                return Err(ModelError::Stream(msg.to_owned()));
            }
            _ => {}
        }
        Ok(())
    }

    fn drain_fallback(&mut self) -> Result<Vec<AssistantContent>, ModelError> {
        let mut out = Vec::new();
        for (_, item) in std::mem::take(&mut self.items) {
            match item {
                PartialItem::Done(blocks) => out.extend(blocks),
                PartialItem::Message { text } => {
                    if !text.is_empty() {
                        out.push(AssistantContent::Text { text });
                    }
                }
                PartialItem::FunctionCall {
                    id,
                    call_id,
                    name,
                    arguments,
                } => {
                    let parsed = parse_arguments_json(Some(&Value::String(arguments)))?;
                    let mut tc = ModelToolCall::new(id, name, parsed);
                    if let Some(cid) = call_id {
                        tc = tc.with_call_id(cid);
                    }
                    out.push(AssistantContent::ToolCall(tc));
                }
                PartialItem::Reasoning { id, summary, text } => {
                    let summary = if summary.is_empty() {
                        Vec::new()
                    } else {
                        vec![summary]
                    };
                    out.push(AssistantContent::Reasoning {
                        id,
                        summary,
                        text: (!text.is_empty()).then_some(text),
                        signature: None,
                        encrypted: None,
                        provider_kind: Some(ReasoningProviderKind::OpenAiResponses),
                    });
                }
            }
        }
        if !self.fallback_text.is_empty() {
            out.push(AssistantContent::Text {
                text: std::mem::take(&mut self.fallback_text),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::model::ModelToolDefinition;

    #[test]
    fn cache_keys_partition_accounts_sessions_and_heads_but_not_input_or_token_refresh() {
        let openai = |key: &str| OpenAiResponsesModel::openai(None, key.into(), "mock".into(), None).unwrap();
        let api = openai("account");
        let mut request = ModelRequest {
            cache_scope: Some([3; 32]),
            history_len: 0,
            model: "gpt-5.2".into(),
            system: Some("stable instructions".into()),
            messages: vec![ModelMessage::user("private content")],
            tools: vec![],
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            model_output_limit: None,
            supports_reasoning: false,
        };
        let key = |client: &OpenAiResponsesModel, request: &ModelRequest| {
            client.build_body(request, true).unwrap()["prompt_cache_key"].clone()
        };
        let body = api.build_body(&request, false).unwrap();
        let first = &body["prompt_cache_key"];
        assert!(first.as_str().is_some_and(|k| k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit())));
        assert_eq!(body["store"], false);
        assert_eq!(body["prompt_cache_retention"], "24h");
        assert!(body.get("prompt_cache_options").is_none());
        request.messages.push(ModelMessage::user("different input"));
        assert_eq!(first, &key(&api, &request));
        assert_ne!(first, &key(&openai("another account"), &request));
        request.cache_scope = Some([4; 32]);
        assert_ne!(first, &key(&api, &request));
        request.cache_scope = Some([3; 32]);
        request.system = None;
        assert_ne!(first, &key(&api, &request));

        request.model = "gpt-5.6".into();
        let newer = api.build_body(&request, true).unwrap();
        assert_eq!(newer["prompt_cache_options"], json!({"mode":"implicit","ttl":"12h"}));
        assert!(newer.get("prompt_cache_retention").is_none());
        let proxy = OpenAiResponsesModel::openai(Some("https://proxy.example"), "k".into(), "mock".into(), None).unwrap();
        let compatible = proxy.build_body(&request, true).unwrap();
        assert!(!compatible.as_object().unwrap().keys().any(|k| k.starts_with("prompt_cache")));
        let codex = |token: &str, account: &str| {
            OpenAiResponsesModel::codex(None, token.into(), Some(account.into()), "mock".into()).unwrap()
        };
        let client = codex("old", "account");
        let body = client.build_body(&request, true).unwrap();
        assert_eq!(client.headers(&body).unwrap()["x-session-id"], body["prompt_cache_key"].as_str().unwrap());
        assert_eq!(body["prompt_cache_key"], key(&codex("new", "account"), &request));
        assert_ne!(body["prompt_cache_key"], key(&codex("new", "other"), &request));
        assert!(body.get("prompt_cache_options").is_none());
        request.model = "gpt-5.6-unknown".into();
        let unknown = api.build_body(&request, true).unwrap();
        assert!(unknown.get("prompt_cache_options").is_none() && unknown.get("prompt_cache_retention").is_none());
        request.cache_scope = None;
        assert!(key(&api, &request).is_null());
        assert!(!client.headers(&client.build_body(&request, true).unwrap()).unwrap().contains_key("x-session-id"));
    }

    #[test]
    fn tool_schema_normalization_preserves_strict_and_marks_loose_non_strict() {
        let strict_schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
            "additionalProperties": false
        });
        let strict = ResponsesToolDefinition::function("read", "read", strict_schema.clone());
        assert_eq!(strict.parameters, strict_schema);
        assert!(strict.strict);

        let loose_schema = json!({
            "type": "object",
            "properties": { "a": { "type": "string" }, "opt": { "type": "string" } },
            "required": ["a"]
        });
        let loose = ResponsesToolDefinition::function("mcp_tool", "mcp", loose_schema);
        assert!(!loose.strict);
        assert_eq!(loose.parameters["additionalProperties"], false);
    }

    #[tokio::test]
    async fn openai_responses_stream_reports_headers_cache_deltas_and_incomplete_length() {
        let mut server = mockito::Server::new_async().await;
        for cached in [None, Some(0), Some(3)] {
            let mut usage = json!({
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "output_tokens_details": { "reasoning_tokens": 2 }
            });
            if let Some(value) = cached {
                usage["input_tokens_details"] = json!({ "cached_tokens": value, "cache_write_tokens": 10 - value });
            }
            let delta = json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "content_index": 0,
                "sequence_number": 0,
                "delta": "hello"
            });
            let done = json!({
                "type": "response.completed",
                "sequence_number": 1,
                "response": {
                    "id": "resp_1",
                    "object": "response",
                    "status": "completed",
                    "model": "gpt-4o",
                    "output": [],
                    "usage": usage
                }
            });
            let endpoint = server
                .mock("POST", "/v1/responses")
                .match_header("authorization", "Bearer mock-credential")
                .match_header("x-session-id", "isolated-test")
                .match_body(mockito::Matcher::PartialJson(json!({
                    "model": "gpt-4o",
                    "stream": true,
                    "store": false
                })))
                .with_header("content-type", "text/event-stream")
                .with_body(format!("data: {delta}\n\ndata: {done}\n\n"))
                .expect(1)
                .create_async()
                .await;

            let model = OpenAiResponsesModel::openai(
                Some(&format!("{}/v1", server.url())),
                "mock-credential".into(),
                "gpt-4o".into(),
                Some("isolated-test".into()),
            )
            .unwrap();
            let mut stream = model
                .stream(ModelRequest {
                    cache_scope: None,
                    history_len: 0,
                    model: "gpt-4o".into(),
                    system: None,
                    messages: vec![ModelMessage::user("hello")],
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
            let Some(ModelStreamEvent::Completed(resp)) = events.last() else {
                panic!("missing Completed");
            };
            assert_eq!(resp.content, vec![AssistantContent::Text { text: "hello".into() }]);
            assert_eq!(resp.stop_reason, StopReason::Stop);
            assert_eq!(
                resp.usage,
                Some(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                    cached_input_tokens: cached,
                    cache_write_tokens: cached.map(|read| 10 - read),
                    reasoning_tokens: Some(2),
                })
            );
        }

        // Incomplete due to max_output_tokens maps natively to StopReason::Length.
        let incomplete = json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_inc",
                "status": "incomplete",
                "incomplete_details": { "reason": "max_output_tokens" },
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "cut off" }]
                }]
            }
        });
        let endpoint = server
            .mock("POST", "/v1/responses")
            .with_header("content-type", "text/event-stream")
            .with_body(format!("data: {incomplete}\n\n"))
            .create_async()
            .await;
        let model = OpenAiResponsesModel::openai(
            Some(&format!("{}/v1", server.url())),
            "k".into(),
            "gpt-4o".into(),
            None,
        )
        .unwrap();
        let mut stream = model
            .stream(ModelRequest {
                cache_scope: None,
                history_len: 0,
                model: "gpt-4o".into(),
                system: None,
                messages: vec![ModelMessage::user("hello")],
                tools: vec![],
                max_tokens: Some(16),
                temperature: None,
                reasoning_effort: None,
                model_output_limit: None,
                supports_reasoning: false,
            })
            .await
            .unwrap();
        let mut last = None;
        while let Some(item) = stream.next().await {
            last = Some(item.unwrap());
        }
        endpoint.assert_async().await;
        assert!(matches!(
            last,
            Some(ModelStreamEvent::Completed(ModelResponse {
                stop_reason: StopReason::Length,
                ..
            }))
        ));
    }

    #[tokio::test]
    async fn codex_forces_streaming_and_replays_reasoning_and_tool_calls() {
        let mut server = mockito::Server::new_async().await;
        let sse = concat!(
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"echo","arguments":""}}"#,
            "\n\n",
            r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"q\":"}"#,
            "\n\n",
            r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"\"hi\"}"}"#,
            "\n\n",
            r#"data: {"type":"response.completed","response":{"id":"resp_c","status":"completed","output":[],"usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}}}"#,
            "\n\n",
        );

        let endpoint = server
            .mock("POST", "/codex/responses")
            .match_header("authorization", "Bearer oauth-jwt")
            .match_header("chatgpt-account-id", "acct-123")
            .match_header("originator", "miumiu")
            .match_body(mockito::Matcher::AllOf(vec![
                mockito::Matcher::PartialJson(json!({
                    "model": "gpt-5.4",
                    "store": false,
                    "stream": true,
                    "instructions": "",
                    "reasoning": { "effort": "medium" },
                    "include": ["reasoning.encrypted_content"]
                })),
                mockito::Matcher::Regex(r#""strict"\s*:\s*false"#.into()),
            ]))
            .with_header("content-type", "text/event-stream")
            .with_body(sse)
            .expect(1)
            .create_async()
            .await;

        let model = OpenAiResponsesModel::codex(
            Some(&format!("{}/codex", server.url())),
            "oauth-jwt".into(),
            Some("acct-123".into()),
            "gpt-5.4".into(),
        )
        .unwrap();

        let resp = model
            .complete(ModelRequest {
                cache_scope: None,
                history_len: 0,
                model: "gpt-5.4".into(),
                system: None,
                messages: vec![
                    ModelMessage::user("run"),
                    ModelMessage::Assistant {
                        id: None,
                        content: vec![
                            AssistantContent::Reasoning {
                                id: Some("rs_1".into()),
                                summary: vec!["thought".into()],
                                text: None,
                                signature: None,
                                encrypted: Some("enc_blob".into()),
                                provider_kind: Some(ReasoningProviderKind::OpenAiResponses),
                            },
                            AssistantContent::ToolCall(
                                ModelToolCall::new("fc_prev", "echo", json!({"q": "0"}))
                                    .with_call_id("call_prev"),
                            ),
                        ],
                    },
                    ModelMessage::User {
                        content: vec![UserContent::tool_result(
                            "fc_prev",
                            Some("call_prev".into()),
                            "ok",
                            false,
                        )],
                    },
                ],
                tools: vec![ModelToolDefinition {
                    name: "echo".into(),
                    description: "echo".into(),
                    parameters: json!({"type": "object"}),
                }],
                max_tokens: Some(4096),
                temperature: Some(0.7),
                reasoning_effort: Some(ReasoningEffort::Medium),
                model_output_limit: Some(4096),
                supports_reasoning: true,
            })
            .await
            .unwrap();

        endpoint.assert_async().await;
        assert_eq!(resp.stop_reason, StopReason::ToolCalls);
        assert_eq!(
            resp.content,
            vec![AssistantContent::ToolCall(
                ModelToolCall::new("fc_1", "echo", json!({"q": "hi"})).with_call_id("call_1")
            )]
        );
    }

    #[tokio::test]
    async fn openai_responses_complete_parses_reasoning_and_429_500_errors() {
        let mut server = mockito::Server::new_async().await;
        let ok_mock = server
            .mock("POST", "/v1/responses")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "resp_sync",
                    "status": "completed",
                    "output": [
                        {
                            "type": "reasoning",
                            "id": "rs_out",
                            "summary": [{ "type": "summary_text", "text": "brief" }],
                            "encrypted_content": "enc_xyz"
                        },
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": "sync answer" }]
                        }
                    ],
                    "usage": {
                        "input_tokens": 20,
                        "output_tokens": 10,
                        "total_tokens": 30,
                        "input_tokens_details": { "cached_tokens": 0 }
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let err_mock = server
            .mock("POST", "/v1/responses")
            .with_status(500)
            .with_body(r#"{"error":{"message":"backend failure"}}"#)
            .expect(1)
            .create_async()
            .await;

        let model = OpenAiResponsesModel::openai(
            Some(&format!("{}/v1", server.url())),
            "sk-test".into(),
            "gpt-4o".into(),
            None,
        )
        .unwrap();
        let req = ModelRequest {
            cache_scope: None,
            history_len: 0,
            model: "gpt-4o".into(),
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
        assert_eq!(resp.stop_reason, StopReason::Stop);
        assert_eq!(resp.usage.as_ref().and_then(|u| u.cached_input_tokens), Some(0));
        assert!(matches!(
            &resp.content[0],
            AssistantContent::Reasoning {
                id: Some(id),
                encrypted: Some(enc),
                provider_kind: Some(ReasoningProviderKind::OpenAiResponses),
                ..
            } if id == "rs_out" && enc == "enc_xyz"
        ));

        let err = model.complete(req).await.unwrap_err();
        assert!(err.is_transient());

        ok_mock.assert_async().await;
        err_mock.assert_async().await;
    }
}
