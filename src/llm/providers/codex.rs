//! ChatGPT-subscription provider backed by the official Codex app-server.
//!
//! Credentials remain owned by Codex. MiuMiu speaks the local JSONL protocol
//! and answers dynamic tool calls through its own ToolRegistry and House.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::broadcast;

use crate::agent::types::{AgentEvent, AgentTool, TokenUsage};
use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
use crate::llm::providers::convert::{chat_message_to_rig, rig_messages_to_chat};
use crate::llm::registry::RoutedModel;
use crate::llm::types::{AssistantMessage, ChatMessage, ChatRequest, StopReason};
use crate::tools::registry::ToolRegistry;
use crate::tools::rig_bridge::list_tool_definitions;
use crate::tools::types::{AgentKind, ToolInvocationContext};

const CLIENT_NAME: &str = "miumiu";
const BUILTIN_TOOL_BOUNDARY: &str = "\
You are running as MiuMiu's language model. Use only the dynamic function tools \
provided by the host. Never use Codex built-in shell, file, MCP, app, web, \
browser, sub-agent, or computer tools. The host enforces permissions and will \
reject any built-in tool attempt.";
const NO_TOOL_BOUNDARY: &str = "\
You are running as MiuMiu's language model. No tools are available for this \
request. Answer directly without calling any dynamic or Codex built-in shell, \
file, MCP, app, web, browser, sub-agent, or computer tool.";

struct AppServer {
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    pending: VecDeque<Value>,
}

impl AppServer {
    async fn spawn() -> Result<Self> {
        let binary = crate::llm::codex::binary()
            .context("Codex CLI not found; install Codex and ensure `codex` is on PATH")?;
        Self::spawn_binary(&binary).await
    }

    async fn spawn_binary(binary: &Path) -> Result<Self> {
        crate::llm::codex::ensure_app_server(binary)?;

        let mut child = Command::new(binary)
            .args(["app-server", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("failed to start `codex app-server --stdio`")?;
        let stdin = child
            .stdin
            .take()
            .context("Codex app-server has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("Codex app-server has no stdout")?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "miumiu::codex", "{line}");
                }
            });
        }

        let mut server = Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            next_id: 1,
            pending: VecDeque::new(),
        };
        server.initialize().await?;
        Ok(server)
    }

    async fn initialize(&mut self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": CLIENT_NAME,
                    "title": "MiuMiu",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {
                    "experimentalApi": true,
                    "requestAttestation": false
                }
            }),
        )
        .await?;
        self.write(&json!({"method": "initialized"})).await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({"method": method, "id": id, "params": params}))
            .await?;

        loop {
            let message = self.read_wire().await?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    bail!("{method} failed: {}", protocol_error(error));
                }
                return message
                    .get("result")
                    .cloned()
                    .context("Codex response has no result");
            }
            if message.get("id").is_some() && message.get("method").is_some() {
                self.reject_request(&message).await?;
            } else {
                self.pending.push_back(message);
            }
        }
    }

    async fn interrupt(&mut self, thread_id: &str, turn_id: &str) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({
            "method": "turn/interrupt",
            "id": id,
            "params": {"threadId": thread_id, "turnId": turn_id}
        }))
        .await
    }

    async fn respond(&mut self, id: Value, result: Value) -> Result<()> {
        self.write(&json!({"id": id, "result": result})).await
    }

    async fn reject_request(&mut self, request: &Value) -> Result<()> {
        let Some(id) = request.get("id").cloned() else {
            return Ok(());
        };
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        self.write(&json!({
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("MiuMiu does not permit Codex server request {method}")
            }
        }))
        .await
    }

    async fn write(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(value).context("serialize Codex request")?;
        line.push(b'\n');
        self.stdin
            .write_all(&line)
            .await
            .context("write to Codex app-server")?;
        self.stdin.flush().await.context("flush Codex app-server")
    }

    async fn read(&mut self) -> Result<Value> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(message);
        }
        self.read_wire().await
    }

    async fn read_wire(&mut self) -> Result<Value> {
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .context("read from Codex app-server")?
                .context("Codex app-server closed stdout")?;
            if line.trim().is_empty() {
                continue;
            }
            return serde_json::from_str(&line)
                .with_context(|| format!("invalid Codex app-server JSON: {line}"));
        }
    }
}

struct ToolExecution {
    registry: Arc<ToolRegistry>,
    agent_kind: AgentKind,
    run_context: Option<crate::runtime::run::RunContext>,
    events: broadcast::Sender<AgentEvent>,
    max_calls: usize,
}

struct SessionOutput {
    text: String,
    usage: TokenUsage,
}

pub async fn chat(
    routed: &RoutedModel<'_>,
    _api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    let (system, history, prompt) = split_chat_request(req);
    let out = run_session(
        &routed.model.info.id,
        system,
        history,
        prompt,
        Vec::new(),
        None,
        None,
    )
    .await?;
    Ok(AssistantMessage {
        content: Some(out.text),
        tool_calls: Vec::new(),
        stop_reason: StopReason::Stop,
    })
}

pub async fn run_agent(
    routed: &RoutedModel<'_>,
    _api_key: &str,
    params: AgentRunParams,
) -> Result<AgentRunOutput> {
    let AgentRunParams {
        system_prompt,
        history,
        prompt,
        registry,
        max_turns,
        aborted,
        events,
        model_output_limit: _,
        agent_kind,
        run_context,
    } = params;

    let prior_history = history.clone();
    let chat_history = rig_messages_to_chat(&history);
    let prompt_text = rig_messages_to_chat(std::slice::from_ref(&prompt))
        .into_iter()
        .map(|message| message.text_for_storage())
        .collect::<Vec<_>>()
        .join("\n");
    let tools = list_tool_definitions(registry.clone(), agent_kind);
    let execution = ToolExecution {
        registry,
        agent_kind,
        run_context,
        events: events.clone(),
        max_calls: max_turns.max(1),
    };
    let out = run_session(
        &routed.model.info.id,
        system_prompt,
        chat_history,
        prompt_text,
        tools,
        Some(execution),
        Some(aborted),
    )
    .await?;

    let mut full_history = prior_history;
    full_history.push(prompt);
    if !out.text.is_empty() {
        full_history.push(chat_message_to_rig(&ChatMessage::Assistant(
            out.text.clone(),
        ))?);
    }
    Ok(AgentRunOutput {
        history: full_history,
        stop_reason: StopReason::Stop,
        usage: out.usage,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    model: &str,
    system_prompt: Option<String>,
    history: Vec<ChatMessage>,
    prompt: String,
    tools: Vec<AgentTool>,
    execution: Option<ToolExecution>,
    aborted: Option<Arc<AtomicBool>>,
) -> Result<SessionOutput> {
    if prompt.trim().is_empty() {
        bail!("Codex request has no user prompt");
    }
    let mut server = AppServer::spawn().await?;
    run_session_with_server(
        &mut server,
        model,
        system_prompt,
        history,
        prompt,
        tools,
        execution,
        aborted,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_session_with_server(
    server: &mut AppServer,
    model: &str,
    system_prompt: Option<String>,
    history: Vec<ChatMessage>,
    prompt: String,
    tools: Vec<AgentTool>,
    execution: Option<ToolExecution>,
    aborted: Option<Arc<AtomicBool>>,
) -> Result<SessionOutput> {
    let dynamic_tools = dynamic_tool_specs(&tools);
    let tool_boundary = if dynamic_tools.is_empty() {
        NO_TOOL_BOUNDARY
    } else {
        BUILTIN_TOOL_BOUNDARY
    };
    let instructions = match system_prompt {
        Some(system) if !system.trim().is_empty() => {
            format!("{system}\n\n{tool_boundary}")
        }
        _ => tool_boundary.to_string(),
    };
    let thread = server
        .request(
            "thread/start",
            thread_start_params(model, instructions, tool_boundary, dynamic_tools),
        )
        .await?;
    let thread_id = thread
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .context("thread/start response has no thread id")?
        .to_string();

    let history_items = history_to_response_items(&history);
    if !history_items.is_empty() {
        server
            .request(
                "thread/inject_items",
                json!({"threadId": thread_id, "items": history_items}),
            )
            .await?;
    }

    let turn = server
        .request(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{
                    "type": "text",
                    "text": prompt,
                    "text_elements": []
                }],
                "environments": []
            }),
        )
        .await?;
    let turn_id = turn
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .context("turn/start response has no turn id")?
        .to_string();
    if let Some(execution) = &execution {
        let _ = execution.events.send(AgentEvent::TurnStart { turn: 0 });
    }

    let mut text = String::new();
    let mut usage = TokenUsage::default();
    let mut last_error: Option<String> = None;
    let mut calls: HashMap<(String, String), usize> = HashMap::new();
    loop {
        if aborted
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            server.interrupt(&thread_id, &turn_id).await?;
            bail!("aborted by caller");
        }

        let message = match tokio::time::timeout(Duration::from_millis(100), server.read()).await {
            Ok(message) => message?,
            Err(_) => continue,
        };
        let method = message.get("method").and_then(Value::as_str);
        match method {
            Some("item/agentMessage/delta") => {
                if let Some(delta) = message.pointer("/params/delta").and_then(Value::as_str) {
                    text.push_str(delta);
                    if let Some(execution) = &execution {
                        let _ = execution.events.send(AgentEvent::TextDelta {
                            delta: delta.to_string(),
                        });
                    }
                }
            }
            Some("item/reasoning/summaryTextDelta" | "item/reasoning/textDelta") => {
                if let (Some(delta), Some(execution)) = (
                    message.pointer("/params/delta").and_then(Value::as_str),
                    &execution,
                ) {
                    let _ = execution.events.send(AgentEvent::Reasoning {
                        delta: delta.to_string(),
                    });
                }
            }
            Some("thread/tokenUsage/updated") => {
                if let Some(last) = message.pointer("/params/tokenUsage/last") {
                    usage = parse_usage(last);
                }
            }
            Some("item/tool/call") => {
                handle_tool_call(server, &message, execution.as_ref(), &mut calls).await?;
            }
            Some("item/started") if disallowed_builtin_item(&message) => {
                server.interrupt(&thread_id, &turn_id).await?;
                bail!("Codex attempted a built-in tool; MiuMiu only permits host dynamic tools");
            }
            Some("error") => {
                let will_retry = message
                    .pointer("/params/willRetry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let error = message
                    .pointer("/params/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex turn failed")
                    .to_string();
                if !will_retry {
                    last_error = Some(error);
                }
            }
            Some("turn/completed") => {
                let turn = message
                    .pointer("/params/turn")
                    .context("turn/completed has no turn")?;
                let status = turn
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                if status != "completed" {
                    let error = turn
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or(last_error)
                        .unwrap_or_else(|| format!("Codex turn ended with status {status}"));
                    bail!("{error}");
                }
                if text.is_empty() {
                    text = completed_turn_text(turn);
                }
                return Ok(SessionOutput { text, usage });
            }
            Some(_) if message.get("id").is_some() => {
                server.reject_request(&message).await?;
            }
            _ => {}
        }
    }
}

async fn handle_tool_call(
    server: &mut AppServer,
    request: &Value,
    execution: Option<&ToolExecution>,
    calls: &mut HashMap<(String, String), usize>,
) -> Result<()> {
    let id = request.get("id").cloned().context("tool call has no id")?;
    let params = request.get("params").context("tool call has no params")?;
    let tool = params
        .get("tool")
        .and_then(Value::as_str)
        .context("tool call has no tool name")?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let args_key = serde_json::to_string(&arguments).unwrap_or_default();
    let count = calls
        .entry((tool.to_string(), args_key))
        .and_modify(|count| *count += 1)
        .or_insert(1);

    let Some(execution) = execution else {
        return server
            .respond(
                id,
                dynamic_tool_response(
                    false,
                    "MiuMiu did not register tools for this request".to_string(),
                ),
            )
            .await;
    };
    if *count > execution.max_calls {
        return server
            .respond(
                id,
                dynamic_tool_response(
                    false,
                    format!("tool call limit ({}) reached", execution.max_calls),
                ),
            )
            .await;
    }

    let call_id = params
        .get("callId")
        .and_then(Value::as_str)
        .unwrap_or("codex-tool-call")
        .to_string();
    let fallback_run = params.get("turnId").and_then(Value::as_str).map(|run_id| {
        let thread_id = params
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("codex");
        crate::runtime::run::RunContext::external(thread_id, run_id, execution.agent_kind)
    });
    let mut invocation_context = ToolInvocationContext::new(execution.agent_kind);
    if let Some(run_context) = execution.run_context.clone().or(fallback_run) {
        invocation_context = invocation_context.with_run(run_context);
    }
    let _ = execution.events.send(AgentEvent::ToolStart {
        tool_name: tool.to_string(),
        tool_call_id: call_id.clone(),
        arguments: arguments.clone(),
    });
    let result = execution
        .registry
        .execute(tool, &arguments, &invocation_context)
        .await?;
    let result_text = if result.success {
        serde_json::to_string(&result.output).unwrap_or_else(|_| "null".to_string())
    } else {
        result
            .error
            .clone()
            .unwrap_or_else(|| "tool execution failed".to_string())
    };
    let _ = execution.events.send(AgentEvent::ToolEnd {
        tool_name: tool.to_string(),
        tool_call_id: call_id,
        result: result_text.clone(),
        success: result.success,
        error: result.error.clone(),
    });
    server
        .respond(id, dynamic_tool_response(result.success, result_text))
        .await
}

fn dynamic_tool_specs(tools: &[AgentTool]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.parameters_schema
            })
        })
        .collect()
}

fn thread_start_params(
    model: &str,
    instructions: String,
    tool_boundary: &str,
    dynamic_tools: Vec<Value>,
) -> Value {
    json!({
        "model": model,
        "cwd": std::env::temp_dir().to_string_lossy(),
        "runtimeWorkspaceRoots": [],
        "approvalPolicy": "never",
        "sandbox": "read-only",
        "config": {
            "web_search": "disabled",
            "mcp_servers": {}
        },
        "baseInstructions": instructions,
        "developerInstructions": tool_boundary,
        "ephemeral": true,
        "environments": [],
        "dynamicTools": dynamic_tools
    })
}

fn dynamic_tool_response(success: bool, text: String) -> Value {
    json!({
        "contentItems": [{"type": "inputText", "text": text}],
        "success": success
    })
}

fn history_to_response_items(history: &[ChatMessage]) -> Vec<Value> {
    history
        .iter()
        .filter_map(|message| match message {
            ChatMessage::System(_) => None,
            ChatMessage::Assistant(_) | ChatMessage::AssistantParts(_) => Some(json!({
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": message.text_for_storage()
                }]
            })),
            _ => Some(json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": message.text_for_storage()
                }]
            })),
        })
        .collect()
}

fn split_chat_request(req: ChatRequest) -> (Option<String>, Vec<ChatMessage>, String) {
    let mut system_parts = req.system_prompt.into_iter().collect::<Vec<_>>();
    let mut messages = Vec::new();
    for message in req.messages {
        match message {
            ChatMessage::System(system) => system_parts.push(system),
            other => messages.push(other),
        }
    }
    let prompt = messages
        .pop()
        .map(|message| message.text_for_storage())
        .unwrap_or_default();
    let system = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    (system, messages, prompt)
}

fn parse_usage(value: &Value) -> TokenUsage {
    TokenUsage {
        input_tokens: value
            .get("inputTokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        output_tokens: value
            .get("outputTokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        total_tokens: value
            .get("totalTokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    }
}

fn completed_turn_text(turn: &Value) -> String {
    turn.get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("agentMessage"))
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

fn disallowed_builtin_item(message: &Value) -> bool {
    matches!(
        message.pointer("/params/item/type").and_then(Value::as_str),
        Some(
            "commandExecution"
                | "fileChange"
                | "mcpToolCall"
                | "collabAgentToolCall"
                | "webSearch"
                | "imageGeneration"
        )
    )
}

fn protocol_error(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown protocol error")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::house::broker::House;
    use crate::tools::types::{Tool, ToolHandler};
    use std::os::unix::fs::PermissionsExt;

    struct EchoHandler;

    #[async_trait::async_trait]
    impl ToolHandler for EchoHandler {
        async fn execute(&self, input: &Value, _context: &ToolInvocationContext) -> Result<Value> {
            Ok(json!({"echoed": input}))
        }
    }

    fn echo_execution(events: broadcast::Sender<AgentEvent>) -> ToolExecution {
        let house = Arc::new(House::new(vec![]));
        let mut registry = ToolRegistry::new(house);
        registry.register(Tool {
            name: "echo".to_string(),
            description: "Echo input".to_string(),
            input_schema: json!({"type": "object"}),
            required_tickets: Vec::new(),
            allowed_agent_types: vec![AgentKind::Main],
            handler: Arc::new(EchoHandler),
        });
        ToolExecution {
            registry: Arc::new(registry),
            agent_kind: AgentKind::Main,
            run_context: None,
            events,
            max_calls: 2,
        }
    }

    fn write_executable(path: &Path, source: &str) {
        std::fs::write(path, source).unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn creates_dynamic_tool_specs_for_codex() {
        let specs = dynamic_tool_specs(&[AgentTool {
            name: "weather".to_string(),
            description: "Get weather".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {"city": {"type": "string"}}
            }),
        }]);
        assert_eq!(specs[0]["type"], "function");
        assert_eq!(specs[0]["name"], "weather");
        assert_eq!(
            specs[0]["inputSchema"]["properties"]["city"]["type"],
            "string"
        );
    }

    #[test]
    fn thread_start_is_ephemeral_and_blocks_codex_builtin_access() {
        let params = thread_start_params(
            "gpt-test",
            BUILTIN_TOOL_BOUNDARY.to_string(),
            BUILTIN_TOOL_BOUNDARY,
            vec![json!({"type": "function", "name": "echo"})],
        );
        assert_eq!(params["ephemeral"], true);
        assert_eq!(params["sandbox"], "read-only");
        assert_eq!(params["approvalPolicy"], "never");
        assert_eq!(params["runtimeWorkspaceRoots"], json!([]));
        assert_eq!(params["environments"], json!([]));
        assert_eq!(params["config"]["web_search"], "disabled");
        assert_eq!(params["config"]["mcp_servers"], json!({}));
        assert_eq!(params["developerInstructions"], BUILTIN_TOOL_BOUNDARY);
    }

    #[test]
    fn no_tool_threads_explicitly_forbid_all_tools() {
        let params = thread_start_params(
            "gpt-test",
            NO_TOOL_BOUNDARY.to_string(),
            NO_TOOL_BOUNDARY,
            Vec::new(),
        );
        assert_eq!(params["dynamicTools"], json!([]));
        assert_eq!(params["developerInstructions"], NO_TOOL_BOUNDARY);
    }

    #[test]
    fn serializes_history_as_response_items() {
        let items = history_to_response_items(&[
            ChatMessage::System("system".to_string()),
            ChatMessage::User("hello".to_string()),
            ChatMessage::Assistant("hi".to_string()),
        ]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[1]["role"], "assistant");
    }

    #[test]
    fn parses_token_usage_and_completed_text() {
        let usage = parse_usage(&json!({
            "inputTokens": 10,
            "outputTokens": 4,
            "totalTokens": 14
        }));
        assert_eq!(usage.total_tokens, 14);
        let text = completed_turn_text(&json!({
            "items": [
                {"type": "reasoning", "text": "no"},
                {"type": "agentMessage", "text": "hello"}
            ]
        }));
        assert_eq!(text, "hello");
    }

    #[tokio::test]
    async fn app_server_round_trips_a_house_gated_dynamic_tool() {
        let temp = tempfile::tempdir().unwrap();
        let fake = temp.path().join("codex");
        write_executable(
            &fake,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  printf '%s\n' 'codex-cli 0.145.0'
  exit 0
fi
IFS= read -r initialize
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r initialized
printf '%s\n' '{"method":"item/tool/call","id":91,"params":{"threadId":"thread-1","turnId":"turn-1","callId":"call-1","namespace":null,"tool":"echo","arguments":{"text":"hello"}}}'
IFS= read -r tool_response
IFS= read -r finish
success=false
case "$tool_response" in
  *'"success":true'*) success=true ;;
esac
case "$tool_response" in
  *echoed*) ;;
  *) success=false ;;
esac
printf '{"id":2,"result":{"toolResponseValid":%s}}\n' "$success"
"#,
        );

        let (events, mut receiver) = broadcast::channel(8);
        let execution = echo_execution(events);

        let mut server = AppServer::spawn_binary(&fake).await.unwrap();
        let request = server.read().await.unwrap();
        let mut calls = HashMap::new();
        handle_tool_call(&mut server, &request, Some(&execution), &mut calls)
            .await
            .unwrap();
        let result = server.request("finish", json!({})).await.unwrap();
        assert_eq!(result["toolResponseValid"], true);

        assert!(matches!(
            receiver.try_recv().unwrap(),
            AgentEvent::ToolStart { tool_name, .. } if tool_name == "echo"
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            AgentEvent::ToolEnd {
                tool_name,
                success: true,
                ..
            } if tool_name == "echo"
        ));
    }

    #[tokio::test]
    async fn full_session_streams_text_tools_and_usage_over_jsonl() {
        let temp = tempfile::tempdir().unwrap();
        let fake = temp.path().join("codex");
        write_executable(
            &fake,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  printf '%s\n' 'codex-cli 0.145.0'
  exit 0
fi
IFS= read -r initialize
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r initialized
IFS= read -r thread_start
printf '%s\n' '{"id":2,"result":{"thread":{"id":"thread-1"}}}'
IFS= read -r turn_start
printf '%s\n' '{"id":3,"result":{"turn":{"id":"turn-1"}}}'
printf '%s\n' '{"method":"item/tool/call","id":91,"params":{"threadId":"thread-1","turnId":"turn-1","callId":"call-1","namespace":null,"tool":"echo","arguments":{"text":"hello"}}}'
IFS= read -r tool_response
valid_success=false
valid_output=false
case "$tool_response" in
  *'"success":true'*) valid_success=true ;;
esac
case "$tool_response" in
  *echoed*) valid_output=true ;;
esac
if [ "$valid_success" != "true" ] || [ "$valid_output" != "true" ]; then
  printf '%s\n' '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","items":[],"status":"failed","error":{"message":"invalid tool response"}}}}'
  exit 0
fi
printf '%s\n' '{"method":"item/agentMessage/delta","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"message-1","delta":"tool complete"}}'
printf '%s\n' '{"method":"thread/tokenUsage/updated","params":{"threadId":"thread-1","turnId":"turn-1","tokenUsage":{"last":{"inputTokens":12,"outputTokens":3,"totalTokens":15}}}}'
printf '%s\n' '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","items":[],"status":"completed","error":null}}}'
"#,
        );

        let (events, mut receiver) = broadcast::channel(16);
        let execution = echo_execution(events);
        let tools = list_tool_definitions(execution.registry.clone(), AgentKind::Main);
        let mut server = AppServer::spawn_binary(&fake).await.unwrap();
        let output = run_session_with_server(
            &mut server,
            "gpt-test",
            Some("Be concise".to_string()),
            Vec::new(),
            "Use echo".to_string(),
            tools,
            Some(execution),
            None,
        )
        .await
        .unwrap();

        assert_eq!(output.text, "tool complete");
        assert_eq!(output.usage.input_tokens, 12);
        assert_eq!(output.usage.output_tokens, 3);
        assert_eq!(output.usage.total_tokens, 15);

        let mut saw_start = false;
        let mut saw_end = false;
        let mut streamed = String::new();
        while let Ok(event) = receiver.try_recv() {
            match event {
                AgentEvent::ToolStart { tool_name, .. } if tool_name == "echo" => saw_start = true,
                AgentEvent::ToolEnd {
                    tool_name, success, ..
                } if tool_name == "echo" => saw_end = success,
                AgentEvent::TextDelta { delta } => streamed.push_str(&delta),
                _ => {}
            }
        }
        assert!(saw_start);
        assert!(saw_end);
        assert_eq!(streamed, "tool complete");
    }
}
