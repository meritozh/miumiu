//! P1-4: Real HTTP/SSE wire test for the shadow side-channel.
//!
//! Spins up a local OpenAI Responses-API SSE server on 127.0.0.1:0 and drives a
//! *real* `ResponsesCompletionModel` (built against that server, with a fake API
//! key) through the production agent loop. This is the wire-level counterpart of
//! `shadow_on_off_requests_are_byte_identical` (which only used
//! `MockCompletionModel`).
//!
//! Assertions:
//!  * shadow off vs shadow on send byte-identical request bodies to `/responses`.
//!  * Two shadow-on runs with different `cached_tokens` produce records whose
//!    `cache_status` is Hit (cached>0) then Miss (cached=0).
//!  * The last run is recorded.
//!  * The serialized records never contain the fake API key or the prompt body
//!    (only digests / whitelisted usage).
//!
//! No external network, no user credentials, tempdir only.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use miumiu_contracts::features::{standard_snapshot, FeatureScopeId};
use miumiu_contracts::llm::{AgentEvent, AgentRunBudget};
use miumiu_core::RunContext;
use miumiu_storage_contracts::ShadowIterationRecord;
use plugin_llm::agent_loop::{run_agent_with_model, AgentRunControl, AgentRunParams};
use plugin_llm::ShadowIterationSink;
use plugin_tools::ToolRegistry;
use rig_core::completion::Message as RigMessage;
use rig_core::message::UserContent;
use rig_core::providers::openai::{self, responses_api::ResponsesCompletionModel};
use rig_core::OneOrMany;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

const CANARY_KEY: &str = "CANARY_KEY_abc123";
const CANARY_PROMPT: &str = "CANARY_PROMPT_BODY_xyz789";

/// State shared between the local SSE server and the test body.
#[derive(Default)]
struct ServerState {
    /// Raw request bodies received on POST /responses (in call order).
    bodies: Mutex<Vec<Vec<u8>>>,
    /// Increments per inbound request; drives the usage we echo back.
    call_count: AtomicUsize,
}

/// Build the SSE payload for one completion, varying `cached_tokens` by call.
fn sse_payload(call: usize) -> String {
    // calls 0 and 1 → cached=3 (Hit); call 2 → cached=0 (Miss).
    let cached = if call <= 1 { 3u64 } else { 0u64 };
    let delta = json!({
        "output_index": 0,
        "type": "response.output_text.delta",
        "content_index": 0,
        "sequence_number": 0,
        "delta": "hello"
    });
    let completed = json!({
        "type": "response.completed",
        "sequence_number": 1,
        "response": {
            "id": "resp_1",
            "object": "response",
            "created_at": 0,
            "status": "completed",
            "model": "test-model",
            "output": [],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "input_tokens_details": { "cached_tokens": cached },
                "output_tokens_details": { "reasoning_tokens": 0 }
            }
        }
    });
    format!("data: {}\n\ndata: {}\n\n", delta, completed)
}

async fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    // Read headers.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        let n = match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let headers = &buf[..header_end];
    let content_length = headers
        .windows(100)
        .map(|w| String::from_utf8_lossy(w).to_string())
        .find_map(|line| {
            let l = line.to_lowercase();
            l.split("content-length:").nth(1).and_then(|v| {
                v.trim()
                    .lines()
                    .next()
                    .and_then(|n| n.trim().parse::<usize>().ok())
            })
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
    state.bodies.lock().unwrap().push(body);

    let call = state.call_count.fetch_add(1, Ordering::SeqCst);
    let sse = sse_payload(call);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        sse.len(),
        sse
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

/// Start the local SSE server; returns the bound address and the shared state.
async fn spawn_server() -> (SocketAddr, Arc<ServerState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(ServerState::default());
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

#[derive(Default)]
struct CapturingSink {
    records: Mutex<Vec<ShadowIterationRecord>>,
    /// Captured (name, value, labels) triples for the metrics-leak check.
    metrics: Mutex<Vec<(String, f64, Vec<(String, String)>)>>,
}

impl ShadowIterationSink for CapturingSink {
    fn record_iteration(&self, record: ShadowIterationRecord) -> anyhow::Result<()> {
        self.records.lock().unwrap().push(record);
        Ok(())
    }
    fn observe_metric(&self, name: &str, value: f64, labels: &[(String, String)]) {
        self.metrics
            .lock()
            .unwrap()
            .push((name.to_string(), value, labels.to_vec()));
    }
}

fn build_params(sink: Option<Arc<dyn ShadowIterationSink>>, shadow_on: bool) -> AgentRunParams {
    let (tx, _rx) = broadcast::channel::<AgentEvent>(16);
    let prompt = RigMessage::User {
        content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
            text: CANARY_PROMPT.to_string(),
        })),
    };
    AgentRunParams {
        system_prompt: Some("be terse".to_string()),
        history: Vec::new(),
        prompt: prompt.clone(),
        canonical_prompt: prompt,
        registry: Arc::new(ToolRegistry::new()),
        control: Arc::new(AgentRunControl::new(AgentRunBudget::default())),
        max_context_messages: 20,
        max_context_tokens: None,
        aborted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        events: tx,
        model_output_limit: 4096,
        feature_scope: FeatureScopeId::GLOBAL,
        feature_snapshot: Arc::new(standard_snapshot()),
        run_context: Some(RunContext::chat("thread-wire", &standard_snapshot())),
        context: None,
        replay_guard: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        model_context_limit: 0,
        model_input_limit: None,
        explicit_context_budget: None,
        shadow_planner_enabled: shadow_on,
        shadow_sink: sink,
        model_id: "test-model".to_string(),
        provider_id: "test-provider".to_string(),
    }
}

fn build_model(addr: SocketAddr) -> ResponsesCompletionModel {
    let base_url = format!("http://{addr}/v1");
    let client = openai::Client::builder()
        .api_key(CANARY_KEY)
        .base_url(&base_url)
        .build()
        .expect("openai client builds");
    ResponsesCompletionModel::new(client, "test-model")
}

#[tokio::test]
async fn real_sse_shadow_on_off_byte_identical_and_records_usage() {
    let (addr, state) = spawn_server().await;
    let capturing = Arc::new(CapturingSink::default());
    let sink: Arc<dyn ShadowIterationSink> = capturing.clone();

    // Run A: shadow off.
    let model = build_model(addr);
    let params_a = build_params(None, false);
    run_agent_with_model(model, params_a)
        .await
        .expect("run A (shadow off) succeeds");

    // Run B: shadow on, cached=3.
    let model = build_model(addr);
    let params_b = build_params(Some(sink.clone()), true);
    run_agent_with_model(model, params_b)
        .await
        .expect("run B (shadow on) succeeds");

    // Run C: shadow on, cached=0.
    let model = build_model(addr);
    let params_c = build_params(Some(sink.clone()), true);
    run_agent_with_model(model, params_c)
        .await
        .expect("run C (shadow on) succeeds");

    // Exactly one model dispatch per run.
    let bodies = state.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3, "expected exactly 3 wire requests");

    // shadow off (A) vs shadow on (B) → byte-identical request body.
    assert_eq!(
        bodies[0], bodies[1],
        "shadow on/off must send byte-identical /responses bodies"
    );

    // Shadow records: B (Hit) then C (Miss).
    let records = capturing.records.lock().unwrap();
    assert_eq!(
        records.len(),
        2,
        "two shadow-on runs each record one iteration"
    );
    use miumiu_contracts::llm::CacheStatus;
    assert_eq!(
        records[0].cache_status,
        CacheStatus::Hit,
        "cached=3 must record CacheStatus::Hit"
    );
    assert_eq!(
        records[1].cache_status,
        CacheStatus::Miss,
        "cached=0 must record CacheStatus::Miss"
    );

    // The last call is recorded (records[1] is from run C, a miss).
    let last_json = serde_json::to_string(&records[1]).unwrap();
    assert!(
        last_json.contains("miss"),
        "last record must carry the miss status"
    );

    // Persistence hygiene: no credential, no prompt body in any record. The
    // `provider_raw` projection is whitelist-only (usage sub-fields); it must
    // never carry the API key or prompt body.
    for record in records.iter() {
        let json = serde_json::to_string(record).unwrap();
        assert!(
            !json.contains(CANARY_KEY),
            "shadow record must not contain the API key"
        );
        assert!(
            !json.contains(CANARY_PROMPT),
            "shadow record must not contain the prompt body (only digests)"
        );
        if let Some(usage) = &record.model_usage {
            if let Some(raw) = &usage.tokens.provider_raw {
                let raw_str = serde_json::to_string(raw).unwrap();
                assert!(
                    !raw_str.contains(CANARY_KEY),
                    "provider_raw must not contain the API key"
                );
                assert!(
                    !raw_str.contains(CANARY_PROMPT),
                    "provider_raw must not contain the prompt body"
                );
            }
        }
    }
}

// --- P1-5: canary injection security ---------------------------------------

#[tokio::test]
async fn canary_does_not_leak_into_persisted_outputs() {
    use miumiu_contracts::observability::ShadowMetricObserver;
    use plugin_metrics::Metrics;

    let (addr, state) = spawn_server().await;
    let capturing = Arc::new(CapturingSink::default());
    let sink: Arc<dyn ShadowIterationSink> = capturing.clone();

    // A real Metrics handle so we can snapshot the counters it receives.
    let metrics = Arc::new(Metrics::new());

    let model = build_model(addr);
    let params = build_params(Some(sink.clone()), true);
    run_agent_with_model(model, params)
        .await
        .expect("canary run succeeds");

    // Route captured metric observations through the real Metrics and snapshot.
    {
        let captured = capturing.metrics.lock().unwrap();
        for (name, value, _labels) in captured.iter() {
            ShadowMetricObserver::observe(&*metrics, name, *value);
        }
    }
    let metrics_snapshot = metrics.snapshot();

    // The wire body legitimately carries the prompt + Authorization (production
    // request). That is expected — the assertion is about what gets PERSISTED by
    // the shadow side-channel, not what the upstream provider sees.
    let bodies = state.bodies.lock().unwrap();
    assert!(bodies.len() >= 1, "at least one dispatch");
    drop(bodies);

    // 1. ShadowIterationRecord JSON contains no canary.
    let records = capturing.records.lock().unwrap();
    assert!(
        !records.is_empty(),
        "shadow recorded at least one iteration"
    );
    for record in records.iter() {
        let json = serde_json::to_string(record).unwrap();
        assert!(
            !json.contains(CANARY_KEY),
            "record JSON must not contain the API key canary"
        );
        assert!(
            !json.contains(CANARY_PROMPT),
            "record JSON must not contain the prompt canary"
        );

        // 2. segment_digests are 32-byte blake3 digests, never the original text.
        for seg in &record.segment_digests {
            assert_eq!(
                seg.digest.len(),
                32,
                "segment digest must be a 32-byte blake3 hash"
            );
            // The digest is bytes; the canary is a printable string. It must not
            // appear anywhere in the serialized segment view.
            let seg_json = serde_json::to_string(seg).unwrap();
            assert!(!seg_json.contains(CANARY_PROMPT));
            assert!(!seg_json.contains(CANARY_KEY));
        }

        // 3. provider_raw (if any) is whitelist usage only — no prompt/keys.
        if let Some(usage) = &record.model_usage {
            if let Some(raw) = &usage.tokens.provider_raw {
                let raw_str = serde_json::to_string(raw).unwrap();
                assert!(!raw_str.contains(CANARY_KEY));
                assert!(!raw_str.contains(CANARY_PROMPT));
                // provider_raw must only carry usage keys, never request body keys.
                // (`input_tokens` is a usage field and is expected; we check for
                // actual request-body keys, not the substring "input".)
                for forbidden in [
                    "messages",
                    "instructions",
                    "\"role\"",
                    "\"input\":[",
                    "content",
                ] {
                    assert!(
                        !raw_str.contains(forbidden),
                        "provider_raw must not carry request-body key `{forbidden}`"
                    );
                }
            }
        }
    }

    // 4. Metrics snapshot + captured metric triples contain no canary.
    let snap_json = serde_json::to_string(&metrics_snapshot).unwrap();
    assert!(!snap_json.contains(CANARY_KEY));
    assert!(!snap_json.contains(CANARY_PROMPT));
    for (name, _value, labels) in capturing.metrics.lock().unwrap().iter() {
        assert!(!name.contains(CANARY_KEY));
        assert!(!name.contains(CANARY_PROMPT));
        for (k, v) in labels {
            assert!(!k.contains(CANARY_KEY));
            assert!(!k.contains(CANARY_PROMPT));
            assert!(!v.contains(CANARY_KEY));
            assert!(!v.contains(CANARY_PROMPT));
        }
    }
}
