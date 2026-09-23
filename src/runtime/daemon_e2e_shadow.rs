//! E2E acceptance for the real daemon shadow side-channel.
//!
//! Boots the *real* daemon entry — `Runtime::start::<DefaultBundle>` (the same
//! call the daemon loop at `src/daemon/loop.rs:61` makes) — points its
//! configured LLM provider at a locally-spun OpenAI-compatible
//! chat-completions SSE fixture on 127.0.0.1, and drives real chat turns
//! through `SessionAgent::run_turn`.
//!
//! Lives inside the root crate (not `crates/plugin-llm/tests/`) because the
//! daemon entry and the `pub(crate)` `Runtime` handles (metrics, store) only
//! exist here; `plugin-llm` must not depend on the root crate.
//!
//! No external network, no user credentials, tempdir + 127.0.0.1 only.

#![cfg(test)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use miumiu_storage_contracts::RunStoreLease;

const CANARY_KEY: &str = "CANARY_E2E_KEY_abc123";
const CANARY_PROMPT: &str = "CANARY_E2E_PROMPT_BODY_xyz789";

// ---------------------------------------------------------------------------
// Robust local OpenAI-compatible chat-completions SSE fixture.
//
// Deliberately does NOT use the old `headers.windows(100)` body sniffing from
// `real_sse_shadow.rs` (which silently passed when the body was empty). We
// parse the request line, headers until the exact `\r\n\r\n` terminator, and
// read exactly `Content-Length` body bytes.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum UsageMode {
    Hit,
    Miss,
    #[default]
    NotReported,
}

#[derive(Default)]
struct FixtureState {
    bodies: Mutex<Vec<Vec<u8>>>,
    call: AtomicUsize,
    policy: Mutex<Vec<UsageMode>>,
    tool_call_on: Mutex<Vec<usize>>,
    facts: Mutex<Vec<String>>,
}

impl FixtureState {
    fn set_policy(&self, policy: Vec<UsageMode>) {
        *self.policy.lock().unwrap() = policy;
    }
    fn tool_call_on(&self, calls: Vec<usize>) {
        *self.tool_call_on.lock().unwrap() = calls;
    }
    fn policy_for(&self, call: usize) -> UsageMode {
        self.policy
            .lock()
            .unwrap()
            .get(call)
            .copied()
            .unwrap_or(UsageMode::NotReported)
    }
    fn should_tool_call(&self, call: usize) -> bool {
        self.tool_call_on.lock().unwrap().contains(&call)
    }
    fn reset(&self) {
        self.bodies.lock().unwrap().clear();
        self.facts.lock().unwrap().clear();
        self.call.store(0, Ordering::SeqCst);
    }
}

fn json_chunk(text: &str) -> Value {
    serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "test-model",
        "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }]
    })
}

fn sse_for(call: usize, mode: UsageMode, tool_call: bool) -> String {
    let cached = match mode {
        UsageMode::Hit => 3u64,
        UsageMode::Miss | UsageMode::NotReported => 0u64,
    };
    let has_cached = !matches!(mode, UsageMode::NotReported);

    let text_chunk = json_chunk("hello");

    let mid_chunk: Value = if tool_call {
        serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": { "tool_calls": [{
                    "index": 0,
                    "id": format!("call_{call}"),
                    "type": "function",
                    "function": { "name": "read", "arguments": "{\"path\":\".\"}" }
                }] },
                "finish_reason": null
            }]
        })
    } else {
        json_chunk(" world")
    };

    let usage = if has_cached {
        serde_json::json!({
            "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
            "input_tokens": 10, "output_tokens": 5,
            "prompt_tokens_details": { "cached_tokens": cached },
            "input_tokens_details": { "cached_tokens": cached }
        })
    } else {
        serde_json::json!({
            "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
            "input_tokens": 10, "output_tokens": 5
        })
    };
    let done_choice = if tool_call {
        serde_json::json!([{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }])
    } else {
        serde_json::json!([{ "index": 0, "delta": {}, "finish_reason": "stop" }])
    };
    let terminal = serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "test-model",
        "choices": done_choice,
        "usage": usage
    });

    format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        text_chunk, mid_chunk, terminal
    )
}

struct ParsedRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

async fn read_exact_request(stream: &mut TcpStream) -> Option<ParsedRequest> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        let n = match stream.read(&mut tmp).await {
            Ok(0) => return None,
            Ok(n) => n,
            Err(_) => return None,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
    };
    let head = &buf[..header_end];
    let head_str = String::from_utf8_lossy(head);
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let content_length = head_str
        .lines()
        .find_map(|l| {
            let lower = l.to_lowercase();
            lower
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().ok().unwrap_or(0))
        })
        .unwrap_or(0);

    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[body_start..body_start + content_length].to_vec();
    Some(ParsedRequest { method, path, body })
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn handle_connection(mut stream: TcpStream, state: Arc<FixtureState>) {
    // The fixture reads exactly one request and then closes the connection
    // (`connection: close`). The loop is a defensive read-pump that always
    // returns after the first exchange, which is intentional for this test
    // double, hence the explicit allow.
    #[allow(clippy::never_loop)]
    loop {
        let req = match read_exact_request(&mut stream).await {
            Some(req) => req,
            None => return,
        };
        let body = req.body.clone();
        let ok_json: Option<Value> = serde_json::from_slice(&body).ok();
        let has_model = ok_json.as_ref().and_then(|v| v.get("model")).is_some();
        let has_msgs = ok_json
            .as_ref()
            .and_then(|v| v.get("messages").or(v.get("input")))
            .is_some();
        let fact = format!(
            "{}|{}|{}|{}|{}",
            req.method,
            req.path,
            !body.is_empty(),
            has_model,
            has_msgs
        );
        state.facts.lock().unwrap().push(fact);
        state.bodies.lock().unwrap().push(body);
        let call = state.call.fetch_add(1, Ordering::SeqCst);

        let sse = sse_for(call, state.policy_for(call), state.should_tool_call(call));
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
            sse.len(),
            sse
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
        return;
    }
}

async fn spawn_fixture() -> (SocketAddr, Arc<FixtureState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(FixtureState::default());
    let state_clone = state.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let s = state_clone.clone();
                    tokio::spawn(async move { handle_connection(stream, s).await });
                }
                Err(_) => break,
            }
        }
    });
    (addr, state)
}

// ---------------------------------------------------------------------------
// Runtime boot helper.
// ---------------------------------------------------------------------------

use crate::memory::paths::RuntimePaths;
use crate::runtime::chat_runtime::Runtime;

fn paths_for(tmp: &tempfile::TempDir) -> RuntimePaths {
    RuntimePaths::resolve(tmp.path().to_str().unwrap())
}

async fn boot_runtime(tmp: &tempfile::TempDir, base_url: &str, shadow_on: bool) -> Runtime {
    let paths = paths_for(tmp);
    paths.bootstrap_directories().unwrap();
    let cfg_path = std::path::PathBuf::from(&paths.config);
    std::fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "shadowPlannerEnabled": shadow_on,
            "llm": {
                "providers": {
                    "openrouter": {
                        "apiKey": CANARY_KEY,
                        "baseUrl": base_url,
                        "models": {
                            "test-model": {
                                "limit": { "context": 128000, "output": 4096 },
                                "capabilities": { "tools": true, "reasoning": false, "attachment": false }
                            }
                        }
                    }
                },
                "routing": {
                    "chat": { "provider": "openrouter", "model": "test-model" },
                    "memory_dream": { "provider": "openrouter", "model": "test-model" },
                    "memory_lawyer": { "provider": "openrouter", "model": "test-model" },
                    "general": { "provider": "openrouter", "model": "test-model" }
                }
            },
            "agents": crate::runtime::config::AgentProfilesConfig::default()
        }))
        .unwrap(),
    )
    .unwrap();
    Runtime::start::<crate::composition::DefaultBundle>(&paths)
        .await
        .expect("daemon runtime starts against local fixture")
}

async fn drain_run_id(
    conv_rx: &mut tokio::sync::broadcast::Receiver<crate::runtime::conversation::ConversationEvent>,
) -> String {
    use crate::runtime::conversation::ConversationEvent;
    let mut run_id = String::new();
    for _ in 0..64 {
        match conv_rx.try_recv() {
            Ok(ConversationEvent::TurnStarted { run_id: rid, .. }) => {
                run_id = rid;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    run_id
}

async fn run_one_turn(runtime: &Runtime, prompt: &str) -> String {
    let session = runtime.default_session().clone();
    let mut conv_rx = session.subscribe_conversation();
    runtime.run_turn(prompt).await.expect("turn completes");
    drain_run_id(&mut conv_rx).await
}

async fn run_named_turn(runtime: &Runtime, session_id: &str, prompt: &str) -> String {
    let session = runtime.create_session(session_id).await;
    let mut conv_rx = session.subscribe_conversation();
    session.run_turn(prompt).await.expect("turn completes");
    drain_run_id(&mut conv_rx).await
}

// ===========================================================================
// Custom Responses-API E2E fixture (parallel to the chat-completions one).
//
// Boots the real daemon at `providers.custom` + `routing.* = custom`, which
// routes every dispatch through rig's `ResponsesCompletionModel` to
// `POST {base}/v1/responses`. This fixture speaks ONLY the Responses SSE
// dialect (`response.output_text.delta` / `response.completed`, usage via
// `input_tokens`/`output_tokens`/`total_tokens`/`input_tokens_details.
// cached_tokens`) and captures request HEADERS so the configurable
// `x-session-id` is asserted end-to-end. It deliberately never emits
// `chat.completion` chunks nor `prompt_tokens`.
// ===========================================================================

const CUSTOM_API_KEY: &str = "CANARY_CUSTOM_KEY_abc123";
const CUSTOM_CANARY_PROMPT: &str = "CANARY_CUSTOM_PROMPT_xyz789";
const CUSTOM_SESSION_ID: &str = "custom-e2e-session-789";

/// Per-call server behavior on the Responses endpoint.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum RspScript {
    /// 200 OK, full SSE; cached=3 (maps to CacheStatus::Hit).
    #[default]
    OkHit,
    /// 200 OK, full SSE; cached=0 (maps to CacheStatus::Miss).
    OkMiss,
    /// 200 OK, full SSE, no cache details (NotReported).
    OkNotReported,
    /// 500 Internal Server Error.
    Http500,
    /// 200 OK headers + one partial delta event, then the connection closes
    /// mid-stream (no `response.completed`).
    SseHalfClose,
}

#[derive(Default)]
struct RspFixtureState {
    requests: Mutex<Vec<RspCaptured>>,
    call: AtomicUsize,
    script: Mutex<Vec<RspScript>>,
}

#[derive(Debug, Clone)]
struct RspCaptured {
    method: String,
    path: String,
    /// Lowercased header name -> raw value.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RspFixtureState {
    fn set_script(&self, script: Vec<RspScript>) {
        *self.script.lock().unwrap() = script;
    }
    fn script_for(&self, call: usize) -> RspScript {
        self.script
            .lock()
            .unwrap()
            .get(call)
            .copied()
            .unwrap_or(RspScript::OkNotReported)
    }
}

fn responses_usage(cached: u64, has_cached: bool) -> Value {
    let mut usage = serde_json::json!({
        "input_tokens": 10,
        "output_tokens": 5,
        "total_tokens": 15,
        "output_tokens_details": { "reasoning_tokens": 0 },
    });
    if has_cached {
        usage["input_tokens_details"] = serde_json::json!({ "cached_tokens": cached });
    }
    usage
}

/// Build the Responses SSE wire bytes for one successful completion.
fn responses_sse(cached: u64, has_cached: bool) -> String {
    let delta = serde_json::json!({
        "output_index": 0,
        "type": "response.output_text.delta",
        "content_index": 0,
        "sequence_number": 0,
        "delta": "hello"
    });
    let completed = serde_json::json!({
        "type": "response.completed",
        "sequence_number": 1,
        "response": {
            "id": "resp_1",
            "object": "response",
            "created_at": 0,
            "status": "completed",
            "model": "test-model",
            "output": [],
            "usage": responses_usage(cached, has_cached)
        }
    });
    format!(
        "event: response.output_text.delta\ndata: {delta}\n\n         event: response.completed\ndata: {completed}\n\n"
    )
}

/// Read a full request line + headers + Content-Length body, retaining the
/// header map (so the fixture can assert `x-session-id` and `Authorization`).
async fn read_responses_request(stream: &mut TcpStream) -> Option<RspCaptured> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        let n = match stream.read(&mut tmp).await {
            Ok(0) => return None,
            Ok(n) => n,
            Err(_) => return None,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
    };
    let head = &buf[..header_end];
    let head_str = String::from_utf8_lossy(head);
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[body_start..body_start + content_length].to_vec();
    Some(RspCaptured {
        method,
        path,
        headers,
        body,
    })
}

async fn handle_responses_connection(mut stream: TcpStream, state: Arc<RspFixtureState>) {
    let Some(req) = read_responses_request(&mut stream).await else {
        return;
    };
    let call = state.call.fetch_add(1, Ordering::SeqCst);
    let script = state.script_for(call);
    state.requests.lock().unwrap().push(req);

    match script {
        RspScript::Http500 => {
            let body = b"upstream exploded";
            let response = format!(
                "HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.write_all(body).await;
            let _ = stream.flush().await;
        }
        RspScript::SseHalfClose => {
            // Stream a partial delta, then terminate with a `response.failed`
            // terminal event (equivalent to a mid-stream break). rig treats a
            // clean EOF after a partial delta as a successful empty completion,
            // so we must emit a terminal failure event to surface the error.
            let partial = serde_json::json!({
                "output_index": 0,
                "type": "response.output_text.delta",
                "content_index": 0,
                "sequence_number": 0,
                "delta": "partial"
            });
            let failed = serde_json::json!({
                "type": "response.failed",
                "sequence_number": 1,
                "response": {
                    "id": "resp_partial",
                    "object": "response",
                    "created_at": 0,
                    "status": "failed",
                    "model": "test-model",
                    "output": [],
                    "error": { "message": "upstream stream broke mid-delta", "code": "stream_interrupted" }
                }
            });
            let body = format!(
                "event: response.output_text.delta\ndata: {partial}\n\n                 event: response.failed\ndata: {failed}\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
        RspScript::OkHit | RspScript::OkMiss | RspScript::OkNotReported => {
            let (cached, has_cached) = match script {
                RspScript::OkHit => (3u64, true),
                RspScript::OkMiss => (0u64, true),
                _ => (0u64, false),
            };
            let sse = responses_sse(cached, has_cached);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                sse.len(),
                sse
            );
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            let _ = stream.flush().await;
        }
    }
}

async fn spawn_responses_fixture() -> (SocketAddr, Arc<RspFixtureState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(RspFixtureState::default());
    let state_clone = state.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let s = state_clone.clone();
                    tokio::spawn(async move { handle_responses_connection(stream, s).await });
                }
                Err(_) => break,
            }
        }
    });
    (addr, state)
}

/// Boot the real daemon against the Custom Responses provider. Every task
/// route (chat / memory_dream / memory_lawyer / general) points at `custom`
/// so background memory traffic still hits Responses (and would perturb the
/// exact request count rather than silently escape).
async fn boot_custom_runtime(
    tmp: &tempfile::TempDir,
    base_url: &str,
    shadow_on: bool,
    with_session_header: bool,
) -> Runtime {
    let paths = paths_for(tmp);
    paths.bootstrap_directories().unwrap();
    let cfg_path = std::path::PathBuf::from(&paths.config);

    let mut providers = serde_json::json!({
        "custom": {
            "apiKey": CUSTOM_API_KEY,
            "baseUrl": base_url,
            "models": {
                "test-model": {
                    "limit": { "context": 128000, "output": 4096 },
                    "capabilities": { "tools": false, "reasoning": false, "attachment": false }
                }
            }
        }
    });
    if with_session_header {
        providers["custom"]["sessionId"] = serde_json::json!(CUSTOM_SESSION_ID);
    }

    std::fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "shadowPlannerEnabled": shadow_on,
            "llm": {
                "providers": providers,
                "routing": {
                    "chat": { "provider": "custom", "model": "test-model" },
                    "memory_dream": { "provider": "custom", "model": "test-model" },
                    "memory_lawyer": { "provider": "custom", "model": "test-model" },
                    "general": { "provider": "custom", "model": "test-model" }
                }
            },
            "agents": crate::runtime::config::AgentProfilesConfig::default()
        }))
        .unwrap(),
    )
    .unwrap();
    Runtime::start::<crate::composition::DefaultBundle>(&paths)
        .await
        .expect("daemon runtime starts against local Responses fixture")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composition::bundle::Bundle;
    use miumiu_contracts::llm::CacheStatus;

    /// Precisely assert the wire facts: exactly `n` LLM requests, each with a
    /// POST method, an LLM-completions path, a non-empty body, a `model` field
    /// and a `messages`/`input` field. The count is strict (never `>= n`):
    /// background memory-dream requests share this fixture port, so a drifted
    /// count surfaces as a real regression rather than being tolerated.
    fn assert_wire_facts(state: &FixtureState, n: usize) {
        let facts = state.facts.lock().unwrap();
        assert_eq!(
            facts.len(),
            n,
            "expected exactly {n} LLM wire requests; got {}: {:?}",
            facts.len(),
            *facts
        );
        for f in facts.iter() {
            let parts: Vec<&str> = f.split('|').collect();
            assert_eq!(
                parts.len(),
                5,
                "fact must have 5 pipe-separated fields: {f}"
            );
            assert_eq!(
                parts[0], "POST",
                "wire method must be POST, got {}",
                parts[0]
            );
            assert!(
                parts[1].contains("/chat/completions") || parts[1].contains("/responses"),
                "wire path must hit the LLM completions endpoint, got {}",
                parts[1]
            );
            assert_eq!(parts[2], "true", "request body must be non-empty");
            assert_eq!(parts[3], "true", "request body must carry a model field");
            assert_eq!(parts[4], "true", "request body must carry messages/input");
        }
    }

    // A + B: shadow off still records usage; shadow on still records a cache
    // hit. The on/off wire-body equivalence property is now proven byte-exact
    // in plugin-llm (`shadow_on_off_produces_byte_identical_production_request`)
    // with a fixed run_id injected via DI -- the old pair-diff oracle that
    // erased EVERY divergent token (and so green-lit real instruction/model/input
    // drift) has been deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shadow_off_records_usage_and_on_records_cache_hit() {
        let tmp_off = tempfile::tempdir().unwrap();
        let tmp_on = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_fixture().await;
        let base_url = format!("http://{addr}/v1");

        state.set_policy(vec![UsageMode::Hit]);
        let runtime_off = boot_runtime(&tmp_off, &base_url, false).await;
        let run_id_off = run_one_turn(&runtime_off, CANARY_PROMPT).await;
        assert!(!run_id_off.is_empty());
        let bodies_off = state.bodies.lock().unwrap().clone();
        assert_eq!(bodies_off.len(), 1);

        let records_off = runtime_off
            .store
            .scan_shadow_iterations(&run_id_off)
            .expect("scan shadow iterations (off)");
        assert_eq!(
            records_off.len(),
            1,
            "shadow off still records the dispatch"
        );
        let rec = &records_off[0];
        assert!(
            rec.model_usage.is_some(),
            "shadow off record carries model_usage"
        );
        assert_eq!(rec.cache_status, CacheStatus::Hit, "cached=3 -> Hit");
        assert_eq!(
            rec.model_usage.as_ref().unwrap().cache_status,
            Some(CacheStatus::Hit)
        );
        let snap_off = runtime_off.metrics.snapshot();
        assert!(
            snap_off.cache_hits >= 1,
            "cache_hits counter incremented when shadow off: {}",
            snap_off.cache_hits
        );

        runtime_off
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
        drop(runtime_off);

        state.reset();
        let runtime_on = boot_runtime(&tmp_on, &base_url, true).await;
        let run_id_on = run_one_turn(&runtime_on, CANARY_PROMPT).await;
        assert!(!run_id_on.is_empty());
        let bodies_on = state.bodies.lock().unwrap().clone();
        assert_eq!(bodies_on.len(), 1);

        let records_on = runtime_on
            .store
            .scan_shadow_iterations(&run_id_on)
            .expect("scan shadow iterations (on)");
        assert_eq!(records_on.len(), 1);
        let snap_on = runtime_on.metrics.snapshot();
        assert!(
            snap_on.cache_hits >= 1,
            "shadow-on runtime records a cache hit: {}",
            snap_on.cache_hits
        );

        // state.reset() cleared facts before the on-runtime boot above, so
        // exactly one wire request survives (the on-runtime turn).
        assert_wire_facts(&state, 1);

        runtime_on
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }

    // C: single run, three dispatches, Hit/Miss/NotReported in order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn single_run_iterations_hit_miss_not_reported_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_fixture().await;
        let base_url = format!("http://{addr}/v1");
        state.set_policy(vec![
            UsageMode::Hit,
            UsageMode::Miss,
            UsageMode::NotReported,
        ]);
        state.tool_call_on(vec![0, 1]);

        let runtime = boot_runtime(&tmp, &base_url, true).await;
        let run_id = run_one_turn(&runtime, CANARY_PROMPT).await;
        assert!(!run_id.is_empty());

        let records = runtime
            .store
            .scan_shadow_iterations(&run_id)
            .expect("scan shadow iterations");
        assert_eq!(
            records.len(),
            3,
            "one run produced exactly three shadow iterations, got {:?}",
            records.len()
        );
        let iters: Vec<u32> = records.iter().map(|r| r.iteration).collect();
        assert!(
            iters.windows(2).all(|w| w[1] > w[0]),
            "iteration ordinal must be monotonically increasing: {iters:?}"
        );
        let statuses: Vec<CacheStatus> = records.iter().map(|r| r.cache_status).collect();
        assert_eq!(
            statuses,
            vec![
                CacheStatus::Hit,
                CacheStatus::Miss,
                CacheStatus::NotReported
            ],
            "cache status must be Hit/Miss/NotReported in dispatch order"
        );
        assert_eq!(records[2].cache_status, CacheStatus::NotReported);
        assert!(
            records[2].model_usage.is_some(),
            "third iteration still carries usage"
        );
        assert!(records[2].total_latency_ms.is_some());

        let snap = runtime.metrics.snapshot();
        assert_eq!(snap.cache_hits, 1, "exactly one Hit");
        assert_eq!(snap.cache_misses, 1, "exactly one Miss");
        assert_eq!(snap.cache_not_reported, 1, "exactly one NotReported");

        runtime
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }

    // D: two independent sessions produce real WC updates; reopen persists them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_sessions_wc_updates_survive_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_fixture().await;
        let base_url = format!("http://{addr}/v1");
        state.set_policy(vec![UsageMode::Hit, UsageMode::Hit]);

        let runtime = boot_runtime(&tmp, &base_url, true).await;
        let run_a = run_named_turn(&runtime, "wc-session-a", "remember alpha").await;
        let run_b = run_named_turn(&runtime, "wc-session-b", "remember beta").await;
        assert!(!run_a.is_empty());
        assert!(!run_b.is_empty());
        assert_ne!(run_a, run_b);

        let wc_a_before = runtime
            .context
            .working_context_snapshot(&run_a)
            .expect("wc snapshot a")
            .expect("wc a present");
        let wc_b_before = runtime
            .context
            .working_context_snapshot(&run_b)
            .expect("wc snapshot b")
            .expect("wc b present");
        assert!(wc_a_before.revision > 0, "session A WC revision bumped");
        assert!(wc_b_before.revision > 0, "session B WC revision bumped");
        assert_ne!(
            wc_a_before.watermark, wc_b_before.watermark,
            "watermarks differ across runs"
        );

        runtime
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
        drop(runtime);

        let reopened = boot_runtime(&tmp, &base_url, true).await;
        let wc_a_after = reopened
            .context
            .working_context_snapshot(&run_a)
            .expect("wc snapshot a after reopen")
            .expect("wc a still present after reopen");
        let wc_b_after = reopened
            .context
            .working_context_snapshot(&run_b)
            .expect("wc snapshot b after reopen")
            .expect("wc b still present after reopen");
        assert_eq!(wc_a_after.revision, wc_a_before.revision);
        assert_eq!(wc_b_after.revision, wc_b_before.revision);
        assert_eq!(wc_a_after.watermark, wc_a_before.watermark);
        assert_eq!(wc_b_after.watermark, wc_b_before.watermark);
        assert_ne!(wc_a_after.watermark, wc_b_after.watermark);
        drop(state);

        reopened
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }

    // F: canary injection must not leak into any persisted shadow output.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canary_does_not_leak_into_persisted_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_fixture().await;
        let base_url = format!("http://{addr}/v1");
        state.set_policy(vec![UsageMode::Hit]);
        let runtime = boot_runtime(&tmp, &base_url, true).await;

        let run_id = run_one_turn(&runtime, CANARY_PROMPT).await;
        assert!(!run_id.is_empty());

        let records = runtime
            .store
            .scan_shadow_iterations(&run_id)
            .expect("scan shadow iterations");
        assert!(!records.is_empty());
        for rec in &records {
            let json = serde_json::to_string(rec).unwrap();
            assert!(
                !json.contains(CANARY_KEY),
                "record JSON must not leak api key"
            );
            assert!(
                !json.contains(CANARY_PROMPT),
                "record JSON must not leak prompt"
            );
            for seg in &rec.segment_digests {
                assert_eq!(seg.digest.len(), 32, "segment digest is 32-byte blake3");
                let seg_json = serde_json::to_string(seg).unwrap();
                assert!(!seg_json.contains(CANARY_PROMPT));
            }
            if let Some(usage) = &rec.model_usage {
                if let Some(raw) = &usage.tokens.provider_raw {
                    let raw_str = serde_json::to_string(raw).unwrap();
                    assert!(!raw_str.contains(CANARY_KEY));
                    assert!(!raw_str.contains(CANARY_PROMPT));
                    for forbidden in ["messages", "instructions", "content", "\"role\""] {
                        assert!(
                            !raw_str.contains(forbidden),
                            "provider_raw must not carry request key {forbidden}"
                        );
                    }
                }
            }
        }

        let snap = runtime.metrics.snapshot();
        let snap_json = serde_json::to_string(&snap).unwrap();
        assert!(!snap_json.contains(CANARY_KEY));
        assert!(!snap_json.contains(CANARY_PROMPT));

        if let Some(wc) = runtime
            .context
            .working_context_snapshot(&run_id)
            .expect("wc snapshot")
        {
            let wc_json = serde_json::to_string(&wc).unwrap();
            // The real secret surface is the provider api-key canary, which must
            // never appear in any persisted output including the WC snapshot.
            assert!(
                !wc_json.contains(CANARY_KEY),
                "WC snapshot must never contain the canary api key"
            );
            // Field-level prompt-canary policy (replaces the old wholesale
            // "clean || goal == canary" escape hatch). The user prompt may live
            // only in user-owned fields (`goal`, `history_refs[].summary`); every
            // derived/projection field must stay clean.
            let leaks = |text: &str| text.contains(CANARY_PROMPT);
            assert!(
                wc.goal.as_deref().map_or(true, |g| !leaks(g)),
                "goal must be clean"
            );
            assert!(
                wc.constraints.iter().all(|c| !leaks(c)),
                "constraints must be clean"
            );
            assert!(
                wc.plan.iter().all(|p| !leaks(&p.description)),
                "plan must be clean"
            );
            assert!(
                wc.decisions
                    .iter()
                    .all(|d| { !leaks(&d.title) && !leaks(&d.rationale) && !leaks(&d.chosen) }),
                "decisions must be clean"
            );
            assert!(
                wc.blockers.iter().all(|b| !leaks(&b.description)),
                "blockers must be clean"
            );
            assert!(
                wc.open_questions.iter().all(|q| !leaks(q)),
                "open_questions must be clean"
            );
            assert!(
                wc.next_actions.iter().all(|a| !leaks(&a.description)),
                "next_actions must be clean"
            );
            assert!(
                wc.artifact_refs
                    .iter()
                    .all(|a| !leaks(a.description.as_deref().unwrap_or(""))),
                "artifact_refs must be clean"
            );
            assert!(
                wc.unresolved_effects.iter().all(|e| !leaks(&e.description)),
                "unresolved_effects must be clean"
            );
            assert!(
                wc.memory_refs
                    .iter()
                    .all(|m| !leaks(m.summary.as_deref().unwrap_or(""))),
                "memory_refs must be clean"
            );
            // history_refs[].summary is the allowed user-owned excerpt channel.
        }

        runtime
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }

    // F2: Custom-Responses canary field-level assertions. Mirrors F but over
    // the /v1/responses path: no prompt text or provider secret may reach any
    // telemetry field; provider_raw is restricted to the usage whitelist.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_canary_does_not_leak_into_telemetry_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_responses_fixture().await;
        let base_url = format!("http://{addr}/v1");
        state.set_script(vec![RspScript::OkHit]);

        let runtime = boot_custom_runtime(&tmp, &base_url, true, false).await;
        let (run_id, _deltas, result) = run_custom_turn(&runtime, CUSTOM_CANARY_PROMPT).await;
        result.expect("custom canary turn completes");
        assert!(!run_id.is_empty());

        let records = runtime
            .store
            .scan_shadow_iterations(&run_id)
            .expect("scan shadow iterations");
        assert!(
            !records.is_empty(),
            "expected shadow records for custom turn"
        );

        // Whitelist of usage keys allowed inside provider_raw.
        const USAGE_WHITELIST: [&str; 5] = [
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "cached_tokens",
            "reasoning_tokens",
        ];

        for rec in &records {
            let json = serde_json::to_string(rec).unwrap();
            assert!(
                !json.contains(CUSTOM_API_KEY),
                "shadow record JSON must not leak the provider api key"
            );
            assert!(
                !json.contains(CUSTOM_CANARY_PROMPT),
                "shadow record JSON must not leak canary prompt text"
            );

            // segment_digests must be 32-byte blake3 hex (non-plaintext).
            for seg in &rec.segment_digests {
                assert_eq!(seg.digest.len(), 32, "segment digest is 32 bytes");
                let hex: String = seg.digest.iter().map(|b| format!("{:02x}", b)).collect();
                assert!(
                    !hex.contains(CUSTOM_CANARY_PROMPT) && !hex.contains(CUSTOM_API_KEY),
                    "segment digest hex must not contain canary"
                );
            }

            // provider_raw is a usage whitelist projection only.
            if let Some(usage) = &rec.model_usage {
                if let Some(raw) = &usage.tokens.provider_raw {
                    // Every present key (recursively) must be in the usage
                    // whitelist. This is the precise, field-level projection:
                    // request bodies (`input`/`messages`/`content`/`role`) and
                    // auth material cannot appear because no such key is allowed.
                    fn assert_whitelisted(raw: &serde_json::Value, depth: usize) {
                        if depth > 4 {
                            return;
                        }
                        if let Some(map) = raw.as_object() {
                            for (k, v) in map {
                                // Leaf scalar usage keys are whitelisted.
                                let leaf_ok = matches!(
                                    k.as_str(),
                                    "input_tokens"
                                        | "output_tokens"
                                        | "total_tokens"
                                        | "cached_tokens"
                                        | "reasoning_tokens"
                                );
                                // Nested containers may hold only known detail
                                // wrappers; never request/secret payloads.
                                let container_ok = matches!(
                                    k.as_str(),
                                    "input_tokens_details" | "output_tokens_details"
                                );
                                assert!(
                                    leaf_ok || container_ok,
                                    "provider_raw key `{k}` is not in the usage whitelist"
                                );
                                assert_whitelisted(v, depth + 1);
                            }
                        }
                    }
                    assert_whitelisted(raw, 0);
                }
            }
        }

        // Metrics snapshot must not carry either canary.
        let snap = runtime.metrics.snapshot();
        let snap_json = serde_json::to_string(&snap).unwrap();
        assert!(!snap_json.contains(CUSTOM_API_KEY));
        assert!(!snap_json.contains(CUSTOM_CANARY_PROMPT));

        // WC snapshot: user-owned fields may echo the prompt, but never the key.
        if let Some(wc) = runtime
            .context
            .working_context_snapshot(&run_id)
            .expect("wc snapshot")
        {
            let wc_json = serde_json::to_string(&wc).unwrap();
            assert!(
                !wc_json.contains(CUSTOM_API_KEY),
                "WC snapshot must never contain the canary api key"
            );
        }

        runtime
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }

    // G: DefaultBundle mount order.
    #[tokio::test]
    async fn default_bundle_mount_order_and_shadow_sink_present() {
        let names: Vec<String> = crate::composition::DefaultBundle::host_plugins()
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        let idx = |needle: &str| names.iter().position(|n| n == needle);
        let wc = idx("miumiu.working-context").expect("working-context mounted");
        let wc_attach = idx("miumiu.working-context-attach").expect("wc attach mounted");
        let sink = idx("miumiu.shadow-sink").expect("shadow-sink mounted");
        let agents = idx("miumiu.agents").expect("agents mounted");
        assert!(wc < wc_attach, "wc store mounts before attach");
        assert!(wc_attach < sink, "wc attach mounts before shadow-sink");
        assert!(sink < agents, "shadow-sink mounts before agents");
    }

    // -----------------------------------------------------------------------
    // H: Custom Responses API E2E — the daemon MUST speak /v1/responses with
    // an `input` body (never /chat/completions / `messages`), carry the
    // configurable x-session-id header, and map Responses usage.
    // -----------------------------------------------------------------------
    /// Run one turn and always surface `(run_id, streamed_text_deltas, result)`
    /// even when the provider call fails (the run_id + partial deltas are
    /// captured from the conversation broadcast before the error propagates).
    async fn run_custom_turn(
        runtime: &Runtime,
        prompt: &str,
    ) -> (String, Vec<String>, anyhow::Result<()>) {
        use crate::runtime::conversation::ConversationEvent;
        let session = runtime.default_session().clone();
        let mut conv_rx = session.subscribe_conversation();
        let result = runtime.run_turn(prompt).await;
        let mut deltas = Vec::new();
        let mut run_id = String::new();
        for _ in 0..512 {
            match conv_rx.try_recv() {
                Ok(ConversationEvent::TurnStarted { run_id: rid, .. }) => run_id = rid,
                Ok(ConversationEvent::ItemDelta { delta, .. }) => deltas.push(delta),
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        (run_id, deltas, result)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_responses_posts_responses_with_input_and_session_header() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_responses_fixture().await;
        let base_url = format!("http://{addr}/v1");
        state.set_script(vec![RspScript::OkHit]);

        let runtime = boot_custom_runtime(&tmp, &base_url, true, true).await;
        let (run_id, deltas, result) = run_custom_turn(&runtime, CUSTOM_CANARY_PROMPT).await;
        result.expect("custom responses turn completes");
        assert!(!run_id.is_empty());
        assert!(
            deltas.iter().any(|d| d.contains("hello")),
            "assistant text streamed back: {deltas:?}"
        );

        let requests = state.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "exactly one wire request for one turn");
        let req = &requests[0];

        // Method + path: POST /v1/responses, never /chat/completions.
        assert_eq!(req.method, "POST", "method must be POST");
        assert!(
            req.path.contains("/responses"),
            "path must hit the Responses endpoint, got {}",
            req.path
        );
        assert!(
            !req.path.contains("/chat/completions"),
            "custom provider must NOT use chat/completions, got {}",
            req.path
        );

        // Body: non-empty JSON with `model` and `input` (Responses dialect).
        assert!(!req.body.is_empty(), "body must be non-empty");
        let body: Value = serde_json::from_slice(&req.body).expect("body is valid JSON");
        assert!(
            body.get("model")
                .and_then(|m| m.as_str())
                .is_some_and(|m| !m.is_empty()),
            "body must carry a non-empty model field"
        );
        assert!(
            body.get("input").is_some(),
            "Responses API body must carry `input`, not `messages`"
        );

        // Configurable x-session-id header, end to end.
        let session = req
            .headers
            .iter()
            .find(|(k, _)| k == "x-session-id")
            .map(|(_, v)| v.as_str());
        assert_eq!(
            session,
            Some(CUSTOM_SESSION_ID),
            "x-session-id must be the configured value, got {:?}",
            req.headers
        );

        // Auth header present (do NOT echo its value in diagnostics).
        assert!(
            req.headers
                .iter()
                .any(|(k, v)| k == "authorization" && v.starts_with("Bearer ")),
            "Authorization Bearer header must be sent"
        );

        // Usage mapping through the shadow record.
        let records = runtime
            .store
            .scan_shadow_iterations(&run_id)
            .expect("scan shadow iterations");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].cache_status, CacheStatus::Hit, "cached=3 -> Hit");
        assert_eq!(
            records[0].model_usage.as_ref().unwrap().tokens.input_tokens,
            10
        );
        assert_eq!(
            records[0]
                .model_usage
                .as_ref()
                .unwrap()
                .tokens
                .cached_input_tokens,
            Some(3)
        );

        runtime
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }

    // I: HTTP 500 from the Responses endpoint must surface IterationStatus::Error
    // without panicking, and the failing request must still be recorded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_responses_http_500_records_error_and_no_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_responses_fixture().await;
        let base_url = format!("http://{addr}/v1");
        state.set_script(vec![RspScript::Http500]);

        let runtime = boot_custom_runtime(&tmp, &base_url, true, false).await;
        let (run_id, _deltas, result) = run_custom_turn(&runtime, CUSTOM_CANARY_PROMPT).await;
        assert!(
            result.is_err(),
            "provider 500 must propagate as a turn error"
        );
        assert!(
            !run_id.is_empty(),
            "run_id still emitted before the failed dispatch"
        );

        let requests = state.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "the 500 attempt was still dispatched");
        drop(requests);

        let records = runtime
            .store
            .scan_shadow_iterations(&run_id)
            .expect("scan shadow iterations");
        assert_eq!(
            records.len(),
            1,
            "the failed dispatch must still produce exactly one shadow record"
        );
        assert_eq!(
            records[0].status,
            miumiu_storage_contracts::IterationStatus::Error,
            "a 500 dispatch must be recorded as Error"
        );

        runtime
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }

    // J: SSE interruption (partial delta then connection close) must surface
    // Error and must not discard the text already streamed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_responses_sse_interruption_records_error_and_keeps_text() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, state) = spawn_responses_fixture().await;
        let base_url = format!("http://{addr}/v1");
        state.set_script(vec![RspScript::SseHalfClose]);

        let runtime = boot_custom_runtime(&tmp, &base_url, true, false).await;
        let (run_id, deltas, result) = run_custom_turn(&runtime, CUSTOM_CANARY_PROMPT).await;
        assert!(result.is_err(), "truncated SSE must propagate as an error");
        // The partial delta streamed before the drop must not be lost.
        assert!(
            deltas.iter().any(|d| d.contains("partial")),
            "already-streamed partial text must survive the interruption: {deltas:?}"
        );

        let records = runtime
            .store
            .scan_shadow_iterations(&run_id)
            .expect("scan shadow iterations");
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].status,
            miumiu_storage_contracts::IterationStatus::Error,
            "truncated SSE must be recorded as Error"
        );

        runtime
            .shutdown(std::time::Duration::from_secs(2))
            .await
            .unwrap();
    }
}
