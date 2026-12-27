use super::*;
use crate::agent::types::{AgentEvent, TokenUsage};
use crate::features::{standard_snapshot, FeatureId, FeatureScopeId, WORKSPACE_READ};
use crate::llm::providers::agent_loop::{
    run_agent_with_model, AgentRunControl, AgentRunParams, NonReplayableAgentError,
};
use crate::llm::types::{ImageSource, StopReason};
use crate::runtime::conversation::{ConversationItemContent, ConversationStatus};
use crate::runtime::run::RunKind;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use miumiu_contracts::model::{
    AssistantContent, ModelClient, ModelError, ModelMessage, ModelRequest, ModelResponse,
    ModelStream,
};
use crate::llm::providers::mock::{MockModel, MockStreamEvent};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn coordinator() -> (tempfile::TempDir, Arc<ContextCoordinator>) {
    let tmp = tempfile::tempdir().unwrap();
    let database = Arc::new(Database::create(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    (tmp, ContextCoordinator::new(database, runtime).unwrap())
}

async fn turn(coordinator: &Arc<ContextCoordinator>, session: &str) -> Arc<ContextTurn> {
    let run = RunContext::chat(session, &standard_snapshot());
    let record = ConversationTurnRecord::new(session, &run.run_id, RunKind::Chat, "complete the research");
    coordinator
        .begin_turn(run, vec![ChatContentPart::text("complete the research")], record, None)
        .await
        .unwrap()
}

async fn finish(turn: &ContextTurn) {
    turn.emit(AgentEvent::Done { stop_reason: StopReason::Stop, usage: Some(TokenUsage::default()) })
        .await
        .unwrap();
    let (record, _) = turn.projected_turn().await;
    let outcome = turn_outcome(ConversationStatus::Completed, None, None, record.elapsed_ms).unwrap();
    turn.coordinator.close_turn(&turn.run, outcome, None).await.unwrap();
}

/// Closes a chat turn as completed, as the runtime does once its run ends.
async fn close_completed(turn: &ContextTurn) {
    let outcome = turn_outcome(ConversationStatus::Completed, None, None, None).unwrap();
    turn.coordinator.close_turn(&turn.run, outcome, None).await.unwrap();
}

async fn emit_assistant(turn: &ContextTurn, text: &str) -> RecordPin {
    turn.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
    turn.emit(AgentEvent::TextDelta { delta: text.into() }).await.unwrap();
    let pin = turn.last_source().await.unwrap();
    turn.finish_model(&ModelMessage::assistant(text)).await.unwrap();
    pin
}

/// The outcome history recorded for one call: `None` while it has no result.
async fn recorded_outcome(coordinator: &Arc<ContextCoordinator>, session: &str, call_id: &str) -> Option<ToolOutcome> {
    let (session, call_id) = (session.to_owned(), call_id.to_owned());
    let (call, result) = coordinator
        .call(coordinator.access(None, Actor::System), move |store| store.tool_history(&session, &call_id))
        .await
        .unwrap();
    assert!(call.is_some(), "the call is recorded");
    result.map(|result| match result.history.unwrap().kind {
        HistoryKind::ToolResult { outcome, .. } => outcome,
        other => panic!("a result index references {other:?}"),
    })
}

async fn history(coordinator: &Arc<ContextCoordinator>, session: &str) -> Vec<RecordHeader> {
    let mut entries = Vec::new();
    let mut cursor = 0;
    loop {
        let page = coordinator.history(session, cursor, 100).await.unwrap();
        entries.extend(page.entries);
        match page.next_sequence {
            Some(next) => cursor = next,
            None => return entries,
        }
    }
}

fn assert_protocol<'a>(messages: impl Iterator<Item = &'a ModelMessage>) {
    let mut pending = std::collections::HashSet::new();
    for message in messages {
        match message {
            ModelMessage::Assistant { content, .. } => {
                assert!(pending.is_empty(), "unpaired calls before next assistant");
                for c in content.iter() {
                    if let AssistantContent::ToolCall(call) = c {
                        assert!(pending.insert(call.correlation_id().to_owned()));
                    }
                }
            }
            ModelMessage::User { content } => {
                for c in content.iter() {
                    if let Some(cid) = c.tool_result_correlation_id() {
                        assert!(pending.remove(cid), "orphan result {cid}");
                    }
                }
            }
            _ => {}
        }
    }
    assert!(pending.is_empty(), "unpaired tool calls");
}

struct Echo { calls: Arc<AtomicUsize>, bytes: usize }
#[async_trait::async_trait]
impl ToolHandler for Echo {
    async fn execute(&self, input: &Value, _: &ToolInvocationContext) -> anyhow::Result<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "input": input, "original": "完整原文abc".repeat(self.bytes / 15) }))
    }
}

struct TestRegistry {
    registry: Arc<ToolRegistry>,
    registrations: std::sync::Mutex<std::collections::HashMap<String, crate::tools::registry::ToolRegistration>>,
}
impl std::ops::Deref for TestRegistry {
    type Target = Arc<ToolRegistry>;
    fn deref(&self) -> &Self::Target { &self.registry }
}
impl TestRegistry {
    fn register_shared(&self, tool: Tool) {
        let name = tool.name.clone();
        let lease = self.registry.replace_scoped(FeatureScopeId::GLOBAL, tool);
        self.registrations.lock().unwrap().insert(name, lease);
    }
}

fn registry(bytes: usize, calls: Arc<AtomicUsize>) -> TestRegistry {
    let reg = TestRegistry { registry: Arc::new(ToolRegistry::new()), registrations: Default::default() };
    reg.register_shared(Tool {
        name: "echo".into(),
        description: "return the evidence".into(),
        input_schema: json!({ "type": "object" }),
        output_schema: json!({}),
        feature: FeatureId::new(WORKSPACE_READ).unwrap(),
        effect: ToolEffectContract::read_only(),
        distillable: false,
        handler: Arc::new(Echo { calls, bytes }),
    });
    reg
}

fn params(turn: Arc<ContextTurn>, registry: &TestRegistry, events: broadcast::Sender<AgentEvent>, budget: u32) -> AgentRunParams {
    AgentRunParams {
        binding: None,
        continuation: None,
        compaction_summary: None,
        system_prompt: Some("Complete the research task. Do not repeat unknown effects.".into()),
        history: Vec::new(),
        prompt: ModelMessage::user("complete the research"),
        canonical_prompt: ModelMessage::user("complete the research"),
        registry: registry.registry.clone(),
        control: Arc::new(AgentRunControl::new(crate::agent::types::AgentRunBudget {
            max_model_iterations: std::num::NonZeroUsize::new(16),
            ..Default::default()
        })),
        max_context_messages: 48,
        aborted: Arc::new(AtomicBool::new(false)),
        events,
        model_output_limit: 2048,
        feature_scope: FeatureScopeId::GLOBAL,
        feature_snapshot: Arc::new(standard_snapshot()),
        run_context: Some(turn.run.clone()),
        context: Some(turn),
        replay_guard: Arc::new(AtomicBool::new(false)),
        model_context_limit: budget,
        model_input_limit: None,
        model_id: String::new(),
        reasoning_effort: None,
        supports_reasoning: false,
    }
}

#[derive(Clone, Default)]
struct WindowModel {
    steps: Arc<AtomicUsize>,
    checkpoints: Arc<AtomicUsize>,
    fail_checkpoint: bool,
    requests: Arc<std::sync::Mutex<Vec<ModelRequest>>>,
}
#[async_trait::async_trait]
impl ModelClient for WindowModel {
    fn model_id(&self) -> &str {
        "window-model"
    }
    async fn complete(&self, _: ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Protocol("streaming only fixture".into()))
    }
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
        assert_protocol(request.messages.iter());
        let checkpoint = request.tools.is_empty();
        self.requests.lock().unwrap().push(request.clone());
        let mut events = if checkpoint {
            self.checkpoints.fetch_add(1, Ordering::SeqCst);
            if self.fail_checkpoint {
                vec![MockStreamEvent::text("invalid checkpoint")]
            } else {
                vec![MockStreamEvent::text(json!({
                    "goal":"complete the research","constraints":["keep the session"],
                    "progress":[format!("{} steps completed", self.steps.load(Ordering::SeqCst))],
                    "next_step":"continue research"
                }).to_string())]
            }
        } else {
            let step = self.steps.fetch_add(1, Ordering::SeqCst);
            if step < 10 {
                vec![
                    MockStreamEvent::text(format!("evidence {step}: {}", "x".repeat(1800))),
                    MockStreamEvent::tool_call(format!("call-{step}"), "echo", json!({"step":step})),
                ]
            } else {
                vec![MockStreamEvent::text("research complete")]
            }
        };
        events.push(MockStreamEvent::final_response_with_total_tokens(100));
        MockModel::from_stream_turns([events]).stream(request).await
    }
}

#[test]
fn schema_strict_parity_for_the_read_commands_and_envelope_validation() {
    let record = json!({"era":"01M225C4A9MSCM96VQ3ZN38QN6","owner":"local-user","kind":"history","id":"01M225C64H2AD6P9Z5ZMD9YJ09"});
    let pin = json!({"record":record,"revision":1});
    let native = vec![
        json!({"command":"search_history","query":{"text":"detail","session":null,"topic_id":null,"cursor":null,"max_events":100,"max_bytes":65536,"limit":10}}),
        json!({"command":"history","session":"research","after":0,"limit":10}),
        json!({"command":"inspect","pin":pin}),
        json!({"command":"read","pin":pin,"offset":0,"limit":65536}),
    ];
    let schema = super::tool::input_schema();
    let strict = crate::llm::providers::openai_responses::ResponsesToolDefinition::function("context", "", schema.clone());
    assert_eq!(strict.parameters, schema);
    let validator = jsonschema::validator_for(&strict.parameters).unwrap();
    for expected in native {
        assert!(!validator.is_valid(&json!({"request":{"command":expected["command"]}})));
        let envelope = json!({"request":expected});
        assert!(validator.is_valid(&envelope), "{}", expected["command"]);
        let normalized = super::tool::normalize(&envelope).unwrap();
        assert_eq!(normalized, expected);
        serde_json::from_value::<super::tool::Command>(normalized).unwrap();
        assert_eq!(super::tool::normalize(&expected).unwrap(), expected);
    }
    // The commands that wrote ontology records are gone, and so are pins of kinds a model never gets.
    for gone in ["save_note", "save", "define_type", "recall", "relations"] {
        assert!(!validator.is_valid(&json!({"request":{"command":gone}})), "{gone}");
    }
    for kind in ["memory", "object", "action_execution"] {
        let mut other = pin.clone();
        other["record"]["kind"] = json!(kind);
        assert!(super::tool::normalize(&json!({"request":{"command":"inspect","pin":other}})).is_err(), "{kind}");
    }
    let mut extra = json!({"request":{"command":"history","session":"research","after":0,"limit":10}});
    extra["owner"] = json!("someone-else");
    assert!(super::tool::normalize(&extra).is_err());
    let minimal = crate::features::minimal_profile().snapshot().unwrap();
    let reg = registry(8, Arc::new(AtomicUsize::new(0)));
    let (_tmp, coordinator) = coordinator();
    reg.register_shared(coordinator.tool());
    assert!(reg.snapshot(FeatureScopeId::GLOBAL, &minimal).get("context").is_none());
    assert_eq!(coordinator.tool().effect, ToolEffectContract::read_only());
}

/// The context tool never returns a memory, and an expired original reads as
/// a note saying so.
#[tokio::test]
async fn context_tool_refuses_memories_and_reports_an_expired_original() {
    let (_tmp, coordinator) = coordinator();
    let tool = coordinator.tool();
    let memory = remember(&coordinator, MemoryClass::Personal, "a private fact about the owner");
    let reader = RunContext::chat("reader", &standard_snapshot());
    let inv = ToolInvocationContext::global(&standard_snapshot()).with_run(reader.clone()).with_invocation_id("look");
    // A direct call skips the model envelope's schema, and is still refused.
    for request in [json!({"command":"inspect","pin":memory}), json!({"command":"read","pin":memory,"offset":0,"limit":64})] {
        let error = tool.handler.execute(&request, &inv).await.unwrap_err().to_string();
        assert!(error.contains("memories are not readable"), "{error}");
    }

    let old = RunContext::chat("old-chat", &standard_snapshot());
    let original = coordinator.append_once(&old, "said".into(), HistoryKind::Notice, json!({"text":"an old remark"})).await.unwrap();
    let readable = tool.handler.execute(&json!({"command":"read","pin":original.pin,"offset":0,"limit":64}), &inv).await.unwrap();
    assert!(readable["text"].as_str().unwrap().contains("an old remark"));
    coordinator.call(coordinator.access(None, Actor::System), |store| store.expire_session("old-chat")).await.unwrap();
    let read = tool.handler.execute_with_sources(&json!({"command":"read","pin":original.pin,"offset":0,"limit":64}), &inv).await.unwrap();
    assert_eq!((read.value["text"].as_str(), read.value["expired"].as_bool()), (Some("原文已过期"), Some(true)));
    assert!(read.sources.is_empty() && !read.value.to_string().contains("an old remark"));
    // The record's metadata stays; inspect says its original is gone.
    let inspected = tool.handler.execute(&json!({"command":"inspect","pin":original.pin}), &inv).await.unwrap();
    assert_eq!((inspected["original"].as_str(), inspected["expired"].as_bool()), (Some("原文已过期"), Some(true)));
    assert_eq!(inspected["header"]["pin"], serde_json::to_value(&original.pin).unwrap());
}

#[tokio::test]
async fn startup_rebuilds_tool_receipts_and_interrupted_dispatch_never_reexecutes() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("native-only", &standard_snapshot());
    for id in ["finished-call", "interrupted-call"] {
        let start = AgentEvent::ToolStart {
            tool_name: "echo".into(),
            tool_call_id: id.into(),
            arguments: json!({"id":id}),
            effect_contract: ToolEffectContract::non_idempotent_write(),
        };
        // A native turn whose first record is its call; the process dies mid-turn.
        let mark = if id == "finished-call" { TurnMark::Open { kind: TurnKind::Chat } } else { TurnMark::Continue };
        coordinator.append_marked(&run, mark, format!("{}:tool:{id}:call", run.run_id), HistoryKind::ToolCall {
            message_id: None, call_id: id.into(), tool_name: "echo".into(),
        }, serde_json::to_value(start).unwrap(), Vec::new()).await.unwrap();
    }
    let end = AgentEvent::ToolEnd {
        tool_name: "echo".into(), tool_call_id: "finished-call".into(),
        result: "retained original".into(), success: true,
        outcome: crate::tools::types::ToolOutcome::Succeeded, error: None,
    };
    coordinator.append(&run, format!("{}:tool:finished-call:result", run.run_id), HistoryKind::ToolResult {
        call_id: "finished-call".into(), outcome: ToolOutcome::Succeeded,
    }, serde_json::to_value(end).unwrap()).await.unwrap();
    let active = turn(&coordinator, "historical-clock").await;
    let first_frag = emit_assistant(&active, "observed").await;
    finish(&active).await;
    let recovered = coordinator.conversation("historical-clock").await.unwrap();
    let frag_header = history(&coordinator, "historical-clock").await.into_iter().find(|h| h.pin == first_frag).unwrap();
    assert_eq!(recovered[0].items[1].started_at_ts, frag_header.temporal.observed_at_ms as u64);

    let ledger = crate::harness::ledger::AttemptLedger::new(coordinator.state.clone(), None);
    assert_eq!(coordinator.recover_interrupted(&ledger).await.unwrap(), 1);
    assert_eq!(coordinator.recover_interrupted(&ledger).await.unwrap(), 0);
    assert_eq!(recorded_outcome(&coordinator, "native-only", "finished-call").await, Some(ToolOutcome::Succeeded));
    assert_eq!(recorded_outcome(&coordinator, "native-only", "interrupted-call").await, Some(ToolOutcome::EffectUnknown));
    // The settled result, then the close of the turn whose run ended with the process.
    let native = history(&coordinator, "native-only").await;
    assert_eq!(native.len(), 5);
    assert!(matches!(
        &native[4].history.as_ref().unwrap().turn,
        TurnMark::Close { outcome } if outcome.status == TurnStatus::Interrupted
    ));
    assert!(matches!(coordinator.turn_state("native-only", &run.run_id).await.unwrap(), Some(TurnState::Closed(_))));

    // Purged call source and max-depth source chains both settle interrupted calls cleanly.
    let purged = turn(&coordinator, "purged-orphan").await;
    let src = emit_assistant(&purged, "erase").await;
    purged.emit(AgentEvent::ToolStart {
        tool_name: "echo".into(), tool_call_id: "orphan".into(), arguments: json!({"x":1}),
        effect_contract: ToolEffectContract::default(),
    }).await.unwrap();
    coordinator.database.context(coordinator.access(None, Actor::User)).unwrap().purge(OperationId::new(), src).unwrap();

    let deep_run = RunContext::chat("deep-orphan", &standard_snapshot());
    let mut pin = coordinator
        .append_marked(&deep_run, TurnMark::Open { kind: TurnKind::Chat }, "c0".into(), HistoryKind::Notice, Value::Null, Vec::new())
        .await
        .unwrap()
        .pin;
    for d in 1..=31 {
        pin = coordinator.append_with_sources(&deep_run, format!("c{d}"), HistoryKind::Notice, Value::Null, vec![pin]).await.unwrap().pin;
    }
    coordinator.append_with_sources(&deep_run, "deep:call".into(), HistoryKind::ToolCall {
        message_id: None, call_id: "deep".into(), tool_name: "echo".into(),
    }, serde_json::to_value(AgentEvent::ToolStart {
        tool_name: "echo".into(), tool_call_id: "deep".into(), arguments: json!({}),
        effect_contract: ToolEffectContract::default(),
    }).unwrap(), vec![pin]).await.unwrap();
    assert_eq!(coordinator.recover_interrupted(&ledger).await.unwrap(), 2);
    assert_eq!(coordinator.recover_interrupted(&ledger).await.unwrap(), 0);
    // Both results are in history too: content-free, since neither call can be
    // depended on (one is unavailable, the other at the depth limit).
    for (session, call_id) in [("purged-orphan", "orphan"), ("deep-orphan", "deep")] {
        let (session, call_id) = (session.to_owned(), call_id.to_owned());
        let (_, result) = coordinator
            .call(coordinator.access(None, Actor::System), move |store| store.tool_history(&session, &call_id))
            .await
            .unwrap();
        let result = result.expect("an unpaired call gets a result in history");
        assert!(matches!(result.history.as_ref().unwrap().kind, HistoryKind::ToolResult { outcome: ToolOutcome::EffectUnknown, .. }));
        assert_eq!((result.payload.bytes, result.sources.len()), (0, 0));
    }
    for (session, run) in [("purged-orphan", &purged.run.run_id), ("deep-orphan", &deep_run.run_id)] {
        assert!(matches!(coordinator.turn_state(session, run).await.unwrap(), Some(TurnState::Closed(s)) if s.outcome.status == TurnStatus::Interrupted));
    }
    // A fork copies neither an unavailable call nor a content-free result; a
    // copied call left without one is settled again when its copied turn closes.
    let forked = coordinator.fork_session_history("purged-orphan", "purged-fork", None).await.unwrap();
    assert_eq!(forked[0].status, ConversationStatus::Interrupted);
    let deep_fork = RunContext::chat("deep-fork-source", &standard_snapshot());
    let deep_turn = coordinator
        .begin_turn(deep_fork.clone(), vec![ChatContentPart::text("fork me")],
            ConversationTurnRecord::new("deep-fork-source", &deep_fork.run_id, RunKind::Chat, "fork me"), None)
        .await
        .unwrap();
    deep_turn.emit(AgentEvent::ToolStart {
        tool_name: "echo".into(), tool_call_id: "copied".into(), arguments: json!({}),
        effect_contract: ToolEffectContract::default(),
    }).await.unwrap();
    // A content-free result, as a close writes for a call it cannot depend on.
    coordinator.database.context(coordinator.access(Some(&deep_fork), Actor::System)).unwrap().append_history(
        OperationId::new(),
        HistoryInput {
            sources: Vec::new(), session: "deep-fork-source".into(), topic_id: None, event_id: "copied:unknown".into(),
            scope: Scope::Personal, kind: HistoryKind::ToolResult { call_id: "copied".into(), outcome: ToolOutcome::EffectUnknown },
            turn: TurnMark::Continue, media_type: "application/json".into(), occurred_at_ms: 1, expected_sequence: None,
        },
        std::io::empty(),
    ).unwrap();
    close_completed(&deep_turn).await;
    let copy = coordinator.fork_session_history("deep-fork-source", "deep-fork", None).await.unwrap();
    let copied_run = copy[0].run_id.clone();
    let calls = coordinator
        .call(coordinator.access(None, Actor::System), move |store| store.turn_calls("deep-fork", &copied_run, None, 10))
        .await
        .unwrap();
    assert!(matches!(calls.calls.as_slice(), [call] if call.result.as_ref().is_some_and(|r| r.payload.bytes > 0)));
}

#[tokio::test]
async fn startup_walks_only_open_turns_and_ends_those_without_a_live_owner() {
    use crate::harness::ledger::{AttemptLedger, AttemptPhase, AttemptReport, AttemptScope};
    let (tmp, coordinator) = coordinator();
    let start = |id: &str| AgentEvent::ToolStart {
        tool_name: "echo".into(), tool_call_id: id.into(), arguments: json!({"id": id}),
        effect_contract: ToolEffectContract::non_idempotent_write(),
    };
    // A chat turn the process died in, mid-answer and after dispatching a call.
    let crashed = turn(&coordinator, "crashed").await;
    crashed.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
    crashed.emit(AgentEvent::TextDelta { delta: "working on it".into() }).await.unwrap();
    crashed.emit(start("crashed-call")).await.unwrap();
    // A turn closed without its leftovers settled: recovery leaves it as it is.
    let closed = turn(&coordinator, "closed-elsewhere").await;
    closed.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
    closed.emit(start("closed-call")).await.unwrap();
    coordinator
        .append_marked(&closed.run, TurnMark::Close { outcome: TurnOutcome::new(TurnStatus::Completed) },
            format!("{}:closed", closed.run.run_id), HistoryKind::Notice, Value::Null, Vec::new())
        .await
        .unwrap();
    let closed_history = history(&coordinator, "closed-elsewhere").await.len();
    // Three harness runs: one attempt awaits reconciliation of an effect in
    // doubt, one settled but its outcome was never projected (both have a
    // live owner), and one settled and projected.
    let ledger = AttemptLedger::new(coordinator.state.clone(), None);
    let decision = crate::harness::RoutingDecision {
        policy_version: 1, host: "local".into(), advice: None, selected: Some("builtin".into()),
        reason: "builtin_default".into(), candidates: vec![], workspace: None, profile_rev: None,
    };
    let scope = |name: &str| {
        let ws = tmp.path().join(name);
        std::fs::create_dir_all(&ws).unwrap();
        AttemptScope { workspace: Some(ws), ..Default::default() }
    };
    let owned = turn(&coordinator, "owned").await;
    let attempt = ledger.dispatch(&owned.run, None, decision.clone(), scope("owned-ws")).unwrap();
    ledger.accepted(&attempt.key, None).unwrap();
    ledger.action_started(&attempt.key, "act-1", "digest-1", None).unwrap();
    let decided = turn(&coordinator, "decided").await;
    // It was mid-answer when the process died.
    decided.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
    decided.emit(AgentEvent::TextDelta { delta: "almost done".into() }).await.unwrap();
    let attempt = ledger.dispatch(&decided.run, None, decision.clone(), scope("decided-ws")).unwrap();
    ledger.accepted(&attempt.key, None).unwrap();
    ledger.finish(&attempt.key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
    let projected = turn(&coordinator, "projected").await;
    let projected_attempt = ledger.dispatch(&projected.run, None, decision, scope("projected-ws")).unwrap();
    ledger.accepted(&projected_attempt.key, None).unwrap();
    ledger.finish(&projected_attempt.key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
    ledger.ack_projection(&projected_attempt.key).unwrap();
    // The restart: the attempt with an effect in doubt needs reconciliation.
    ledger.recover().unwrap();
    assert!(ledger.pending_projections().unwrap().iter().any(|a| a.key == attempt.key));

    // The crashed turn's message and call, and the unprojected turn's message.
    assert_eq!(coordinator.recover_interrupted(&ledger).await.unwrap(), 3);
    let ended = |session: &'static str, run: String| {
        let coordinator = coordinator.clone();
        async move {
            match coordinator.turn_state(session, &run).await.unwrap() {
                Some(TurnState::Closed(summary)) => Some(summary.outcome.status),
                Some(TurnState::Open(_)) => None,
                None => panic!("{session} has no turn"),
            }
        }
    };
    assert_eq!(ended("crashed", crashed.run.run_id.clone()).await, Some(TurnStatus::Interrupted));
    assert_eq!(ended("owned", owned.run.run_id.clone()).await, None);
    // The projection retry projects the unprojected outcome and ends its turn.
    assert_eq!(ended("decided", decided.run.run_id.clone()).await, None);
    assert_eq!(ended("projected", projected.run.run_id.clone()).await, Some(TurnStatus::Completed));
    // No writer of the open turn outlived the restart: its message ended interrupted.
    assert!(history(&coordinator, "decided").await.iter().any(|h| matches!(
        h.history.as_ref().unwrap().kind,
        HistoryKind::AssistantTerminal { status: MessageStatus::Interrupted, .. }
    )));

    // The unpaired call has an unknown outcome in history and the view.
    let (_, result) = coordinator
        .call(coordinator.access(None, Actor::System), |store| store.tool_history("crashed", "crashed-call"))
        .await
        .unwrap();
    assert!(matches!(result.unwrap().history.unwrap().kind, HistoryKind::ToolResult { outcome: ToolOutcome::EffectUnknown, .. }));
    let view = coordinator.conversation("crashed").await.unwrap();
    assert_eq!(view[0].status, ConversationStatus::Interrupted);
    let call = view[0].items.iter().find(|i| i.item_id == "tool:crashed-call").unwrap();
    assert!(matches!(&call.content, ConversationItemContent::ToolCall { summary, .. } if summary.starts_with("Used echo failed")));
    assert_eq!(call.status, ConversationStatus::Failed);
    assert!(view[0].items.iter().all(|i| i.status != ConversationStatus::Running));

    // The closed turn was not read: no record added, its call still without a result.
    assert_eq!(history(&coordinator, "closed-elsewhere").await.len(), closed_history);
    assert_eq!(recorded_outcome(&coordinator, "closed-elsewhere", "closed-call").await, None);

    // A second walk has nothing left to end or interrupt; the owned turn stays
    // open for its reconciler, the unprojected one for the projection retry.
    assert_eq!(coordinator.recover_interrupted(&ledger).await.unwrap(), 0);
    assert_eq!(ended("owned", owned.run.run_id.clone()).await, None);
    assert_eq!(ended("decided", decided.run.run_id.clone()).await, None);
}

#[tokio::test]
async fn utf8_paging_for_terminal_model_read_and_budgeted_output() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("utf8", &standard_snapshot());
    let original = json!({"text": "完整原文😀跨页".repeat(500)});
    let receipt = coordinator.append_once(&run, "utf8-doc".into(), HistoryKind::Notice, original.clone()).await.unwrap();
    let expected = original.to_string();

    {
        let mut offset = 0;
        let mut restored = String::new();
        let tool = coordinator.tool();
        let inv = ToolInvocationContext::global(&standard_snapshot()).with_run(run.clone()).with_invocation_id("read");
        loop {
            let (text, next) = {
                let res = tool.handler.execute(&json!({"request":{"command":"read","pin":receipt.pin,"offset":offset,"limit":31}}), &inv).await.unwrap();
                (res["text"].as_str().unwrap().to_owned(), res["next_offset"].as_u64())
            };
            assert!(!text.contains('\u{fffd}'));
            restored.push_str(&text);
            match next {
                Some(n) => { assert!(n > offset); offset = n; }
                None => break,
            }
        }
        assert_eq!(restored, expected);
    }

    let source = "原始证据😀\n\"quote\"\\".repeat(400);
    let pin = json!({"record":{"era":"01M225C4A9MSCM96VQ3ZN38QN6","owner":"local-user","kind":"history","id":"01M225C64H2AD6P9Z5ZMD9YJ09"},"revision":1});
    let (mut offset, mut restored) = (0usize, String::new());
    loop {
        let page = json!({"source":pin,"result":{"pin":pin,"text":&source[offset..],"offset":offset,"next_offset":null,"total_bytes":source.len()}});
        let bounded = bounded_tool_output(&page.to_string(), 900);
        assert!(bounded.len() <= 900);
        let value: Value = serde_json::from_str(&bounded).unwrap();
        let text = value["result"]["text"].as_str().unwrap();
        restored.push_str(text);
        match value["result"]["next_offset"].as_u64() {
            Some(n) => { assert!(n as usize > offset); offset = n as usize; }
            None => break,
        }
    }
    assert_eq!(restored, source);
}

#[tokio::test]
async fn purge_invalidates_derived_tool_results_checkpoints_and_display_cache() {
    let (_tmp, coordinator) = coordinator();
    let elsewhere = RunContext::chat("private-source", &standard_snapshot());
    let source = coordinator.append_once(&elsewhere, "private".into(), HistoryKind::Notice, json!({"text":"private-derived-text"})).await.unwrap().pin;
    let active = turn(&coordinator, "copied-context").await;
    let reg = registry(32, Arc::new(AtomicUsize::new(0)));
    reg.register_shared(coordinator.tool());
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("inspect-source", "context", json!({"request":{"command":"inspect","pin":source}})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("private-derived-text"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    run_agent_with_model(model, params(active.clone(), &reg, broadcast::channel(8).0, 32768)).await.unwrap();
    finish(&active).await;
    let copied = history(&coordinator, "copied-context").await.into_iter().find(|h| matches!(h.history.as_ref().unwrap().kind, HistoryKind::ToolResult { .. })).unwrap();
    assert!(copied.sources.contains(&source));
    let owner = coordinator.database.context(coordinator.access(None, Actor::User)).unwrap();
    owner.purge(OperationId::new(), source).unwrap();
    assert!(coordinator.read_payload(copied.pin, 0, 100).await.is_err());
    assert!(!serde_json::to_string(&coordinator.restore_window("copied-context").await.unwrap()).unwrap().contains("private-derived-text"));

    // Purged fragment/call invalidates checkpoints and aggregate display cache too.
    let tp = turn(&coordinator, "tool-purge").await;
    let cp_frag = emit_assistant(&tp, "withdraw-secret").await;
    let call_pin = tp.emit_receipt_with_sources(AgentEvent::ToolStart {
        tool_name: "echo".into(), tool_call_id: "pcall".into(), arguments: json!({"secret":"private-call-copy"}),
        effect_contract: ToolEffectContract::default(),
    }, Vec::new()).await.unwrap();
    tp.emit(AgentEvent::ToolEnd {
        tool_name: "echo".into(), tool_call_id: "pcall".into(), result: "ok".into(), success: true,
        outcome: crate::tools::types::ToolOutcome::Succeeded, error: None,
    }).await.unwrap();
    finish(&tp).await;
    let cp: Value = tp.save_checkpoint(super::window::CheckpointSummary {
        goal: "test".into(), constraints: vec![], progress: vec!["done".into()], next_step: "next".into(),
    }, tp.checkpoint_anchor().await.unwrap()).await.unwrap();
    let cp_pin: RecordPin = serde_json::from_value(cp["header"]["pin"].clone()).unwrap();
    owner.purge(OperationId::new(), cp_frag).unwrap();
    owner.purge(OperationId::new(), call_pin).unwrap();
    assert!(matches!(owner.read(&cp_pin), Err(ContextError::Unavailable(_))));
    let loaded = coordinator.restore_window("tool-purge").await.unwrap();
    let s = serde_json::to_string(&loaded).unwrap();
    assert!(!s.contains("withdraw-secret") && !s.contains("private-call-copy"));
    assert!(!serde_json::to_string(&coordinator.conversation("tool-purge").await.unwrap()).unwrap().contains("private-call-copy"));
}

#[tokio::test]
async fn lagged_subscriber_frozen_image_non_json_and_presentation_purge() {
    let (tmp, coordinator) = coordinator();
    let img_path = tmp.path().join("original.png");
    let img_bytes = vec![23_u8; 600 * 1024];
    std::fs::write(&img_path, &img_bytes).unwrap();
    let parts = vec![
        ChatContentPart::text("explain image"),
        ChatContentPart::Image { source: ImageSource::LocalPath { path: img_path.to_string_lossy().into_owned() }, alt: None },
    ];
    let run = RunContext::chat("lagged", &standard_snapshot());
    let rec = ConversationTurnRecord::new("lagged", &run.run_id, RunKind::Chat, "explain image");
    let active = coordinator.begin_turn(run, parts.clone(), rec, None).await.unwrap();
    std::fs::remove_file(&img_path).unwrap();
    let model_parts = coordinator.frozen_model_parts(&parts, &active.user_parts, parts.clone()).await.unwrap();
    assert!(matches!(&model_parts[1], ChatContentPart::Image { source: ImageSource::Base64 { .. }, .. }));

    let calls = Arc::new(AtomicUsize::new(0));
    let (events, mut subscriber) = broadcast::channel(1);
    let mut fragments: Vec<_> = (0..130).map(|i| MockStreamEvent::text(format!("frag-{i};"))).collect();
    fragments.push(MockStreamEvent::final_response_with_default_usage());
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("ev", "echo", json!({"part":1})), MockStreamEvent::final_response_with_default_usage()],
        fragments,
    ]);
    let reg = registry(900_000, calls.clone());
    let mut p = params(active.clone(), &reg, events, 32768);
    p.context = Some(active.clone());
    run_agent_with_model(model, p).await.unwrap();
    finish(&active).await;
    assert!(matches!(subscriber.try_recv(), Err(broadcast::error::TryRecvError::Lagged(_))));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Non-JSON notice leaves runtime views untouched while remaining byte-readable.
    let expected = serde_json::to_value(coordinator.restore_window("lagged").await.unwrap()).unwrap();
    let sys = coordinator.database.context(coordinator.access(None, Actor::System)).unwrap();
    let raw = sys.append_history(OperationId::new(), HistoryInput {
        sources: vec![], session: "lagged".into(), topic_id: None, event_id: "raw-notice".into(), scope: Scope::Personal,
        kind: HistoryKind::Notice, turn: TurnMark::once(TurnKind::Notice), media_type: "text/plain".into(), occurred_at_ms: 1, expected_sequence: None,
    }, br#"{"session_clear":true}"#.as_slice()).unwrap();
    assert_eq!(serde_json::to_value(coordinator.restore_window("lagged").await.unwrap()).unwrap(), expected);
    assert_eq!(coordinator.read_payload(raw.pin, 0, 8192).await.unwrap().bytes, br#"{"session_clear":true}"#);

    // Presentation preview falls back to earlier readable source after later purge:
    // the turn opens with one snapshot and closes with its final one.
    let mut p_rec = ConversationTurnRecord::new("pres", "pres-run", RunKind::Task, "earlier original");
    let p_run = RunContext::external("pres", "pres-run", &standard_snapshot());
    coordinator
        .append_marked(&p_run, TurnMark::Open { kind: TurnKind::Agent }, "pres-run:view".into(), HistoryKind::Notice, json!({ "presentation": p_rec }), Vec::new())
        .await
        .unwrap();
    let first = history(&coordinator, "pres").await.pop().unwrap().pin;
    p_rec.status = ConversationStatus::Completed;
    p_rec.items[0].content = ConversationItemContent::UserMessage { text: "later purged".into(), attachments: vec![] };
    let outcome = turn_outcome(ConversationStatus::Completed, None, None, None).unwrap();
    coordinator.close_turn(&p_run, outcome, Some(&p_rec)).await.unwrap();
    let later = history(&coordinator, "pres").await.pop().unwrap().pin;
    coordinator.database.context(ContextAccess::new(OWNER, Actor::User)).unwrap().purge(OperationId::new(), later.clone()).unwrap();
    let view = coordinator.conversation("pres").await.unwrap();
    assert_eq!(view[0].items[0].source.as_ref(), Some(&first));
    assert!(coordinator.read_payload(later, 0, 8192).await.is_err());
}

fn remember(coordinator: &ContextCoordinator, class: MemoryClass, text: &str) -> RecordPin {
    let owner = coordinator.database.context(coordinator.access(None, Actor::User)).unwrap();
    let body = MemoryBody { class, text: text.into(), origin: MemoryOrigin::Owner };
    owner.save_memory(OperationId::new(), MemoryInput { body, sources: Vec::new() }).unwrap().pin
}

fn recalled(prefix: &str, class: &str) -> Vec<String> {
    let lists: Value = serde_json::from_str(prefix.split_once('\n').unwrap().1).unwrap();
    lists[class].as_array().map_or_else(Vec::new, |items| items.iter().map(|v| v.as_str().unwrap().to_owned()).collect())
}

#[tokio::test]
async fn memory_prefix_takes_the_newest_personal_memories_and_the_best_knowledge_within_budget() {
    let (_tmp, coordinator) = coordinator();
    let query = "when is the zircon deploy window";
    assert!(coordinator.memory_prefix(query, true).await.unwrap().is_none());
    // Five personal memories of 611 bytes each: the newest three fit in 2 KiB.
    for i in 0..5 {
        remember(&coordinator, MemoryClass::Personal, &format!("personal-{i} {}", "p".repeat(600)));
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    for i in 0..12 {
        remember(&coordinator, MemoryClass::Knowledge, &format!("zircon fact {i} {}", "k".repeat(900)));
    }
    remember(&coordinator, MemoryClass::Knowledge, "the zircon deploy window is Tuesday");
    remember(&coordinator, MemoryClass::Knowledge, "an unrelated cobalt note");

    let prefix = coordinator.memory_prefix(query, true).await.unwrap().unwrap();
    assert!(prefix.len() <= 8192, "{} bytes", prefix.len());
    let personal = recalled(&prefix, "personal");
    assert_eq!(personal.iter().map(|t| &t[..10]).collect::<Vec<_>>(), ["personal-4", "personal-3", "personal-2"]);
    let knowledge = recalled(&prefix, "knowledge");
    assert_eq!(knowledge[0], "the zircon deploy window is Tuesday", "more matched terms rank first");
    assert!(knowledge.len() > 2 && knowledge.len() < 13, "the budget cuts the matching facts: {}", knowledge.len());
    assert!(!prefix.contains("cobalt"));

    // A provider not trusted with session content gets no personal memory.
    let untrusted = coordinator.memory_prefix(query, false).await.unwrap().unwrap();
    assert!(recalled(&untrusted, "personal").is_empty() && untrusted.contains("Tuesday"));
    // Without a query only personal memories apply; an overlong query is bounded.
    assert_eq!(recalled(&coordinator.memory_prefix(" ", true).await.unwrap().unwrap(), "knowledge"), Vec::<String>::new());
    assert!(coordinator.memory_prefix(&"字".repeat(5000), false).await.unwrap().is_none());
}

#[tokio::test]
async fn window_switches_output_cap_checkpoint_budget_and_invalid_checkpoint() {
    let (_tmp, coordinator) = coordinator();
    // 1. Multi-window compaction preserves single run & full tool sequence.
    let active = turn(&coordinator, "continuous").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let model = WindowModel::default();
    let reg = registry(6000, calls.clone());
    let mut req = params(active.clone(), &reg, broadcast::channel(4).0, 8192);
    req.control = Arc::new(AgentRunControl::new(crate::agent::types::AgentRunBudget {
        max_model_iterations: std::num::NonZeroUsize::new(32),
        ..Default::default()
    }));
    let res = run_agent_with_model(model.clone(), req).await.unwrap();
    assert!(model.checkpoints.load(Ordering::SeqCst) >= 3 && calls.load(Ordering::SeqCst) == 10);
    assert_eq!(res.stop_reason, StopReason::Stop);
    finish(&active).await;
    assert_protocol(coordinator.restore_window("continuous").await.unwrap().iter());

    // 2. Output cap truncation & checkpoint budget parity.
    let cap_turn = turn(&coordinator, "capped").await;
    let usage = TokenUsage {
        output_tokens: 4096,
        ..Default::default()
    };
    let mut cap_req = params(cap_turn.clone(), &registry(128, Arc::new(AtomicUsize::new(0))), broadcast::channel(8).0, 131072);
    cap_req.model_output_limit = 8192;
    let cap_model = MockModel::from_stream_turns([vec![
        MockStreamEvent::text("cut"),
        MockStreamEvent::stop_reason(StopReason::Length),
        MockStreamEvent::final_response(usage),
    ]]);
    let cap_res = run_agent_with_model(cap_model.clone(), cap_req).await.unwrap();
    assert_eq!(cap_model.requests()[0].max_tokens, Some(4096));
    assert_eq!(cap_res.stop_reason, StopReason::Length);

    let budget_turn = turn(&coordinator, "cp-budget").await;
    assert!(coordinator.request_compaction("cp-budget").await.unwrap());
    let bm = WindowModel::default();
    let mut b_req = params(budget_turn.clone(), &registry(128, Arc::new(AtomicUsize::new(0))), broadcast::channel(8).0, 8192);
    b_req.control = Arc::new(AgentRunControl::new(crate::agent::types::AgentRunBudget {
        max_model_iterations: std::num::NonZeroUsize::new(1),
        ..Default::default()
    }));
    let b_res = run_agent_with_model(bm.clone(), b_req).await.unwrap();
    assert_eq!((b_res.stop_reason, bm.checkpoints.load(Ordering::SeqCst)), (StopReason::IterationLimit, 1));

    // 3. Invalid checkpoint retains original window.
    let fail_turn = turn(&coordinator, "failed-cp").await;
    let fm = WindowModel { fail_checkpoint: true, ..WindowModel::default() };
    let fc = Arc::new(AtomicUsize::new(0));
    let freg = registry(6000, fc.clone());
    let err = run_agent_with_model(fm, params(fail_turn, &freg, broadcast::channel(4).0, 8192)).await.err().unwrap();
    assert!(err.is::<NonReplayableAgentError>());
    assert_protocol(coordinator.restore_window("failed-cp").await.unwrap().iter());
}

#[tokio::test]
async fn checkpoint_invalidation_reanchoring_and_nested_child_isolation() {
    let (_tmp, coordinator) = coordinator();
    for _ in 0..4 {
        let a = turn(&coordinator, "long-recovery").await;
        emit_assistant(&a, &"evidence ".repeat(1800)).await;
        finish(&a).await;
        a.save_checkpoint(super::window::CheckpointSummary {
            goal: "research".into(), constraints: vec![], progress: vec!["p".into()], next_step: "c".into(),
        }, a.checkpoint_anchor().await.unwrap()).await.unwrap();
    }
    // Withdrawing a record anywhere advances the availability epoch, so every
    // checkpoint goes stale and the window falls back to the originals.
    let elsewhere = RunContext::chat("elsewhere", &standard_snapshot());
    let withdrawn = coordinator.append_once(&elsewhere, "withdrawn".into(), HistoryKind::Notice, json!({"text":"x"})).await.unwrap().pin;
    coordinator.database.context(coordinator.access(None, Actor::User)).unwrap().retract(OperationId::new(), withdrawn).unwrap();
    let restored = coordinator.restore_window("long-recovery").await.unwrap();
    assert!(serde_json::to_vec(&restored).unwrap().len() > 30_000);
    let active = turn(&coordinator, "long-recovery").await;
    let anchor = active.checkpoint_anchor().await.unwrap();
    active.save_checkpoint(super::window::CheckpointSummary {
        goal: "reanchored".into(), constraints: vec![], progress: vec!["ok".into()], next_step: "done".into(),
    }, anchor).await.unwrap();
    assert_protocol(coordinator.restore_window("long-recovery").await.unwrap().iter());

    // Child checkpoint stays isolated from parent session restore_window. A
    // session holds one open turn at a time, so the child's turn (a run under
    // the parent's, in its session) ends before the parent's opens.
    let parent_run = RunContext::chat("nested", &standard_snapshot());
    let child_run = parent_run.child(RunKind::Subagent, &standard_snapshot());
    let child_rec = ConversationTurnRecord::new(&child_run.session_id, &child_run.run_id, RunKind::Subagent, "child-inst");
    let child = coordinator.begin_turn(child_run.clone(), vec![ChatContentPart::text("child-inst")], child_rec, None).await.unwrap();
    emit_assistant(&child, "child-progress").await;
    finish(&child).await;
    child.save_checkpoint(super::window::CheckpointSummary {
        goal: "child-goal".into(), constraints: vec![], progress: vec![], next_step: "child-next".into(),
    }, child.checkpoint_anchor().await.unwrap()).await.unwrap();
    let parent_rec = ConversationTurnRecord::new("nested", &parent_run.run_id, RunKind::Chat, "complete the research");
    let parent = coordinator.begin_turn(parent_run, vec![ChatContentPart::text("complete the research")], parent_rec, None).await.unwrap();
    emit_assistant(&parent, "parent-done").await;
    finish(&parent).await;
    let parent_win = serde_json::to_string(&coordinator.restore_window("nested").await.unwrap()).unwrap();
    assert!(parent_win.contains("parent-done") && !parent_win.contains("child-"));
    assert!(serde_json::to_string(&coordinator.restore_turn_window_at_epoch(&child_run).await.unwrap().0).unwrap().contains("child-goal"));
}

#[tokio::test]
async fn clear_and_undo_preserve_originals_and_advance_dialogue_revision() {
    let (tmp, coordinator) = coordinator();
    let first = turn(&coordinator, "undo-clear").await;
    emit_assistant(&first, "keep answer").await;
    finish(&first).await;
    let second = turn(&coordinator, "undo-clear").await;
    emit_assistant(&second, "undo answer").await;
    finish(&second).await;
    let before_rev = coordinator.dialogue_revision("undo-clear").unwrap();
    assert!(coordinator.runtime.commit_session_undo("undo-clear", &second.run.run_id).await.unwrap());
    let after_undo_rev = coordinator.dialogue_revision("undo-clear").unwrap();
    assert!(after_undo_rev > before_rev);
    let orig = coordinator.read_payload(second.user.pin.clone(), 0, 8192).await.unwrap().bytes;
    drop((first, second, coordinator));
    let reopened = ContextCoordinator::new(
        Arc::new(Database::open(tmp.path().join("context")).unwrap()),
        Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap()),
    ).unwrap();
    assert_eq!(reopened.dialogue_revision("undo-clear").unwrap(), after_undo_rev);
    let restored = serde_json::to_string(&reopened.restore_window("undo-clear").await.unwrap()).unwrap();
    assert!(restored.contains("keep answer") && !restored.contains("undo answer"));
    let first_user_pin = history(&reopened, "undo-clear")
        .await
        .into_iter()
        .find(|h| matches!(h.history.as_ref().map(|x| &x.kind), Some(HistoryKind::UserMessage)))
        .unwrap()
        .pin;
    assert!(!reopened.read_payload(first_user_pin, 0, 8192).await.unwrap().bytes.is_empty());
    assert!(!orig.is_empty());
    reopened.runtime.clear_chat_session_data("undo-clear").await.unwrap();
    assert!(reopened.dialogue_revision("undo-clear").unwrap() > after_undo_rev);
    assert!(reopened.conversation("undo-clear").await.unwrap().is_empty());
}

#[tokio::test]
async fn cache_usage_survives_model_receipts_and_turn_close() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "usage").await;
    let reg = registry(8, Arc::new(AtomicUsize::new(0)));
    let usage = |read, write| TokenUsage {
        input_tokens: 100, output_tokens: 3, total_tokens: 103,
        cached_input_tokens: Some(read), cache_write_tokens: Some(write), ..Default::default()
    };
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("one", "echo", json!({})), MockStreamEvent::final_response(usage(0, 40))],
        vec![MockStreamEvent::text("answer"), MockStreamEvent::final_response(usage(40, 5))],
    ]);
    let output = run_agent_with_model(model, params(active.clone(), &reg, broadcast::channel(16).0, 16384)).await.unwrap();
    let outcome = turn_outcome(ConversationStatus::Completed, None, Some(&output.usage), None).unwrap();
    coordinator.close_turn(&active.run, outcome, None).await.unwrap();
    let mut receipts = Vec::new();
    for record in history(&coordinator, "usage").await {
        if matches!(record.history.unwrap().kind, HistoryKind::AssistantTerminal { .. }) {
            let page = coordinator.read_payload(record.pin, 0, 8192).await.unwrap();
            let payload: Value = serde_json::from_slice(&page.bytes).unwrap();
            receipts.push(payload["actual_usage"].clone());
        }
    }
    assert_eq!(receipts, [json!(usage(0, 40)), json!(usage(40, 5))]);
    let Some(TurnState::Closed(summary)) = coordinator.turn_state("usage", &active.run.run_id).await.unwrap() else {
        panic!("expected closed turn");
    };
    let stored = summary.outcome.usage.unwrap();
    assert_eq!((stored.input_tokens, stored.cached_input_tokens, stored.cache_write_tokens), (200, Some(40), Some(45)));
}

#[tokio::test]
async fn working_context_revisions_ring_redaction_and_dispatch_telemetry() {
    let (_tmp, coordinator) = coordinator();
    coordinator.set_shadow_planner(true);
    let active = turn(&coordinator, "wc-session").await;
    let _run_guard = crate::runtime::run::RunEngine::new(coordinator.runtime.clone())
        .begin(active.run.clone())
        .await
        .unwrap();
    let access = coordinator.access(Some(&active.run), Actor::System);
    let ctx = coordinator.database.context(access.clone()).unwrap();
    for i in 1..=12 {
        let r = ctx.append_history(OperationId::new(), HistoryInput {
            sources: vec![], session: "wc-session".into(), topic_id: None, event_id: format!("ev-{i}"),
            scope: Scope::Personal, kind: HistoryKind::Notice, turn: TurnMark::Continue, media_type: "text/plain".into(),
            occurred_at_ms: i, expected_sequence: None,
        }, b"PRIVATE PAYLOAD".as_slice()).unwrap();
        working::apply_boundary(&coordinator.database, &coordinator.state, &access, miumiu_contracts::working_context::Boundary::Event(
            miumiu_contracts::working_context::EventRef { sequence: r.history_sequence.unwrap(), kind: miumiu_contracts::working_context::Milestone::Progress, pin: r.pin },
        )).unwrap();
    }
    assert!(working::load_snapshot(&coordinator.database, &coordinator.state, &access, Some(1)).unwrap().is_none());
    let snap = working::load_snapshot(&coordinator.database, &coordinator.state, &access, None).unwrap().unwrap();
    assert_eq!((snap.revision, snap.recent.len()), (13, 8));
    let mut obs = active.observe_model_dispatch(1, Some("PRIVATE SYSTEM"), &[ModelMessage::user("PRIVATE PROMPT")], &[], 2048).await.unwrap();
    obs.mark_first_token();
    obs.finish(working::DispatchStatus::Succeeded, Some(json!({
        "input_tokens": 42, "cached_input_tokens": 0, "cache_write_tokens": 12, "raw": "PRIVATE USAGE"
    })));
    let view = coordinator.chat_working_context("wc-session", &active.run.run_id).await.unwrap().unwrap();
    let dispatch = view.latest_dispatch.unwrap();
    assert_eq!((dispatch.provider_input_tokens, dispatch.cached_input_tokens, dispatch.cache_write_tokens), (Some(42), Some(0), Some(12)));
    let obs2 = active.observe_model_dispatch(2, Some("PRIVATE SYSTEM"), &[ModelMessage::user("PRIVATE PROMPT")], &[], 2048).await.unwrap();
    drop(obs2);
    let persisted = serde_json::to_string(&coordinator.state.scan_prefix(working::NS, [], 30).unwrap()).unwrap();
    assert!(!persisted.contains("PRIVATE"));
    let view = coordinator.chat_working_context("wc-session", &active.run.run_id).await.unwrap().unwrap();
    assert_eq!(view.latest_dispatch.as_ref().unwrap().status, "interrupted");
    assert_eq!(view.latest_dispatch.as_ref().unwrap().cached_input_tokens, None);
    assert!(view.latest_dispatch.as_ref().unwrap().candidate_delta_tokens.is_some());
    coordinator.database.context(ContextAccess::new(OWNER, Actor::User)).unwrap().retract(OperationId::new(), active.user.pin.clone()).unwrap();
    assert!(working::load_snapshot(&coordinator.database, &coordinator.state, &access, None).is_err());
}

/// A child call's turn opens only in a child session and only for the run
/// of the call the session was made for: as an agent turn whose task is
/// sourced from the parent's record of the call, with those sources guarding
/// the turn. A chat turn cannot open there, nor a child turn in a chat
/// session.
#[tokio::test]
async fn a_child_turn_opens_only_in_its_child_session() {
    let (_tmp, coordinator) = coordinator();
    let features = standard_snapshot();
    let parent = turn(&coordinator, "parent").await;
    let task = vec![ChatContentPart::text("look it up")];
    let record = |run: &RunContext| ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Subagent, "look it up");
    let sources = vec![parent.user.pin.clone()];

    let in_chat = parent.run.in_child_session("parent", "stray", &features);
    assert!(coordinator.begin_child_turn(in_chat.clone(), task.clone(), record(&in_chat), sources.clone()).await.is_err());
    let child = coordinator.runtime.child_session("parent", &parent.run.run_id, "call-1").unwrap();
    let elsewhere = RunContext::chat("parent", &features).in_child_session(&child.session, &child.run, &features);
    assert!(coordinator.begin_child_turn(elsewhere.clone(), task.clone(), record(&elsewhere), sources.clone()).await.is_err());

    let run = parent.run.in_child_session(&child.session, &child.run, &features);
    let opened = coordinator.begin_child_turn(run.clone(), task, record(&run), sources.clone()).await.unwrap();
    match coordinator.turn_state(&child.session, &child.run).await.unwrap() {
        Some(TurnState::Open(open)) => assert_eq!((open.kind, open.parent_run.as_deref()), (TurnKind::Agent, Some(parent.run.run_id.as_str()))),
        other => panic!("the child turn should be open, got {other:?}"),
    }
    assert_eq!(history(&coordinator, &child.session).await[0].sources, sources);
    assert!(opened.context_sources().await.contains(&parent.user.pin));
    let chat = RunContext::chat(&child.session, &features);
    let chat_record = ConversationTurnRecord::new(&child.session, &chat.run_id, RunKind::Chat, "hello");
    assert!(coordinator.begin_turn(chat, vec![ChatContentPart::text("hello")], chat_record, None).await.is_err());
}

/// A session holds one open turn at a time: a second run's turn does not
/// open there while the first is open, and opens once it closed. A
/// standalone record of another run lands meanwhile.
#[tokio::test]
async fn a_session_holds_one_open_turn_at_a_time() {
    let (_tmp, coordinator) = coordinator();
    let first = turn(&coordinator, "shared").await;
    let second_run = RunContext::chat("shared", &standard_snapshot());
    let second_record = || ConversationTurnRecord::new("shared", &second_run.run_id, RunKind::Chat, "and now?");
    let open_second = || coordinator.begin_turn(second_run.clone(), vec![ChatContentPart::text("and now?")], second_record(), None);
    let refused = open_second().await.err().expect("the session is busy");
    assert_eq!(
        refused.downcast_ref::<ContextError>().and_then(|e| match e {
            ContextError::Turn(violation) => Some(violation.clone()),
            _ => None,
        }),
        Some(TurnViolation::SessionBusy { open_run: first.run.run_id.clone() })
    );
    assert!(coordinator.turn_state("shared", &second_run.run_id).await.unwrap().is_none(), "the refused open left no turn");
    let receipt = RunContext::chat("shared", &standard_snapshot());
    coordinator.append_once(&receipt, "receipt".into(), HistoryKind::Notice, json!({"text": "a receipt"})).await.unwrap();
    emit_assistant(&first, "first answers").await;
    assert_eq!(coordinator.open_runs("shared").await.unwrap(), [first.run.run_id.clone()]);

    finish(&first).await;
    let second = open_second().await.unwrap();
    emit_assistant(&second, "second answers").await;
    assert!(matches!(coordinator.turn_state("shared", &first.run.run_id).await.unwrap(), Some(TurnState::Closed(_))));
    // The closed turn takes no more records; the open one does.
    assert!(matches!(
        first.emit(AgentEvent::TurnStart { turn: 2 }).await.unwrap_err().downcast_ref::<ContextError>(),
        Some(ContextError::Turn(TurnViolation::NoOpenTurn))
    ));
    emit_assistant(&second, "still open").await;
    finish(&second).await;
    // A second close by any caller leaves the first outcome in place.
    let outcome = turn_outcome(ConversationStatus::Failed, Some("late"), None, None).unwrap();
    coordinator.close_turn(&first.run, outcome, None).await.unwrap();
    match coordinator.turn_state("shared", &first.run.run_id).await.unwrap() {
        Some(TurnState::Closed(summary)) => assert_eq!((summary.outcome.status, summary.outcome.error), (TurnStatus::Completed, None)),
        other => panic!("expected a closed turn, got {other:?}"),
    }
}

/// A direct tool call's turn that its caller leaves without a result (the
/// request is dropped mid-tool, or even while the turn is still opening)
/// closes itself as interrupted, its call's effect unknown, and tells the
/// session's watchers: an input waiting for the session's open turn to end
/// reads the session's turns again.
#[tokio::test]
async fn a_direct_tool_turn_left_without_its_result_closes_and_says_so() {
    use futures::FutureExt;
    let (_tmp, coordinator) = coordinator();
    let mut watched = coordinator.subscribe_presentations();
    let begin = |op: &str| {
        let run = RunContext::external("direct", op, &standard_snapshot());
        let coordinator = coordinator.clone();
        async move { coordinator.begin_direct_tool(&run, "read", &json!({}), ToolEffectContract::read_only()).await }
    };
    let closed = |op: &'static str| {
        let coordinator = coordinator.clone();
        async move {
            let closed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if let Some(TurnState::Closed(summary)) = coordinator.turn_state("direct", op).await.unwrap() {
                        break summary;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            });
            closed.await.unwrap_or_else(|_| panic!("the turn of '{op}' did not close"))
        }
    };

    // Dropped mid-tool, with no result.
    let turn = begin("dropped").await.unwrap();
    assert_eq!(coordinator.open_runs("direct").await.unwrap(), ["dropped"]);
    drop(turn);
    let summary = closed("dropped").await;
    assert_eq!((summary.kind, summary.outcome.status), (TurnKind::Tool, TurnStatus::Interrupted));
    let calls = coordinator
        .call(coordinator.access(None, Actor::System), |s| s.turn_calls("direct", "dropped", None, 10))
        .await
        .unwrap()
        .calls;
    let unknown = |call: &TurnCall| {
        matches!(
            call.result.as_ref().and_then(|r| r.history.as_ref()).map(|h| &h.kind),
            Some(HistoryKind::ToolResult { outcome: mmdb::context::ToolOutcome::EffectUnknown, .. })
        )
    };
    assert!(matches!(calls.as_slice(), [call] if unknown(call)), "{calls:?}");
    match tokio::time::timeout(std::time::Duration::from_secs(10), watched.recv()).await {
        Ok(Ok(ConversationEvent::TurnCompleted { session_id, run_id, status, .. })) => {
            assert_eq!((session_id.as_str(), run_id.as_str(), status), ("direct", "dropped", ConversationStatus::Interrupted))
        }
        other => panic!("expected the session's watchers to hear the turn ended, got {other:?}"),
    }

    // Dropped while the turn was opening: the open runs to its end, and the
    // turn it opened closes.
    let mut opening = Box::pin(begin("opening"));
    assert!(opening.as_mut().now_or_never().is_none(), "the turn is opening");
    tokio::task::yield_now().await;
    drop(opening);
    assert_eq!(closed("opening").await.outcome.status, TurnStatus::Interrupted);
    assert_eq!(coordinator.open_runs("direct").await.unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_step_input_recovered_after_its_turn_closed_stays_in_the_window() {
    use crate::harness::inbox::{Delivery, InputKind, InputReceipt, Projection};
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "late-step").await;
    emit_assistant(&active, "first answer").await;
    finish(&active).await;
    let receipt = InputReceipt {
        session_id: "late-step".into(),
        message_id: "m-1".into(),
        request_id: "r-1".into(),
        sequence: 7,
        kind: InputKind::Steer,
        delivery: Delivery::Step { run_id: active.run.run_id.clone(), step: 1 },
        topic_id: None,
    };
    let projection = Projection::new(&active.run, &receipt, &[ChatContentPart::text("LATE STEER TEXT")]);
    let (written, _) = coordinator.write_step_input(&projection).await.unwrap();
    let header = coordinator.database.context(coordinator.access(None, Actor::System)).unwrap().head(&written.pin.record).unwrap();
    assert_eq!(header.provenance.run.as_deref(), Some(active.run.run_id.as_str()));
    assert!(matches!(header.history.unwrap().turn, TurnMark::Once { kind: TurnKind::Notice, .. }));
    let window = serde_json::to_string(&coordinator.restore_window("late-step").await.unwrap()).unwrap();
    assert!(window.contains("LATE STEER TEXT"));
}

#[tokio::test]
async fn session_reader_cache_pagination_and_purge_invalidation() {
    let (_tmp, coordinator) = coordinator();
    for i in 0..70 {
        let mut rec = ConversationTurnRecord::new("pages", format!("run-{i}"), RunKind::Task, format!("task {i}"));
        rec.status = ConversationStatus::Completed;
        coordinator.present_receipt(&rec, Vec::new()).await.unwrap();
    }
    let first = coordinator.session_reader("pages").await.unwrap();
    let token = first.token().unwrap();
    let view = coordinator.session_reader("pages").await.unwrap();
    assert_eq!(view.token().unwrap(), token);
    let turn = view.turn(69).await.unwrap();
    assert_eq!((turn.run_id.as_str(), view.events_read.load(Ordering::Relaxed)), ("run-69", 1));
    let pin = turn.items[0].source.clone().unwrap();
    coordinator.database.context(coordinator.access(None, Actor::User)).unwrap().purge(OperationId::new(), pin).unwrap();
    assert!(!view.current().await.unwrap());
    assert_eq!(coordinator.session_reader("pages").await.unwrap().len(), 69);
}

#[tokio::test]
async fn per_topic_compaction_preserves_sibling_topic_and_keeps_folded_originals_expandable() {
    let (_tmp, coordinator) = coordinator();
    let topics = crate::runtime::topic::TopicRegistry::new(coordinator.runtime.shared_state());
    coordinator.attach_topics(topics.clone());
    let features = standard_snapshot();

    let topic_a = topics
        .create_topic(
            "multi-topic",
            "Database migration".into(),
            None,
            None,
            miumiu_contracts::topic::TopicRouteSource::ColdStart,
        )
        .unwrap();
    let topic_b = topics
        .create_topic(
            "multi-topic",
            "Frontend theme".into(),
            None,
            None,
            miumiu_contracts::topic::TopicRouteSource::ModelRouter,
        )
        .unwrap();

    // Turn 1 on Topic A with a distinctive original fact that will be compacted.
    let run_a1 = RunContext::chat("multi-topic", &features).with_topic(Some(topic_a.topic_id));
    let mut rec_a1 = ConversationTurnRecord::new(
        "multi-topic",
        &run_a1.run_id,
        RunKind::Chat,
        "Topic A secret constraint: zero-downtime blue-green swap",
    );
    rec_a1.topic_id = Some(topic_a.topic_id);
    let turn_a1 = coordinator
        .begin_turn(
            run_a1.clone(),
            vec![ChatContentPart::text(
                "Topic A secret constraint: zero-downtime blue-green swap",
            )],
            rec_a1,
            None,
        )
        .await
        .unwrap();
    turn_a1
        .finish_model(&ModelMessage::assistant("Understood: zero-downtime blue-green swap."))
        .await
        .unwrap();
    close_completed(&turn_a1).await;

    // Turn 2 on Topic B with a large tool payload that must stay untouched when Topic A compacts.
    let run_b1 = RunContext::chat("multi-topic", &features).with_topic(Some(topic_b.topic_id));
    let mut rec_b1 = ConversationTurnRecord::new(
        "multi-topic",
        &run_b1.run_id,
        RunKind::Chat,
        "Topic B constraint: preserve high-contrast palette",
    );
    rec_b1.topic_id = Some(topic_b.topic_id);
    let turn_b1 = coordinator
        .begin_turn(
            run_b1.clone(),
            vec![ChatContentPart::text(
                "Topic B constraint: preserve high-contrast palette",
            )],
            rec_b1,
            None,
        )
        .await
        .unwrap();
    let large_tool_payload = format!("TOPIC_B_TOOL_PAYLOAD_{}", "x".repeat(4000));
    turn_b1
        .emit(AgentEvent::ToolStart {
            tool_call_id: "b-tool-1".into(),
            tool_name: "read".into(),
            arguments: json!({"path": "theme.json"}),
            effect_contract: crate::tools::types::ToolEffectContract::read_only(),
        })
        .await
        .unwrap();
    turn_b1
        .emit(AgentEvent::ToolEnd {
            tool_call_id: "b-tool-1".into(),
            tool_name: "read".into(),
            success: true,
            outcome: crate::tools::types::ToolOutcome::Succeeded,
            result: large_tool_payload.clone(),
            error: None,
        })
        .await
        .unwrap();
    turn_b1
        .finish_model(&ModelMessage::assistant("Keeping high-contrast palette intact."))
        .await
        .unwrap();
    close_completed(&turn_b1).await;

    // Request compaction on Topic A and run prepare_window_with_control.
    assert!(coordinator
        .request_topic_compaction("multi-topic", Some(topic_a.topic_id))
        .await
        .unwrap());
    let mut history_a = coordinator
        .restore_turn_window_with_topic(&run_a1, None)
        .await
        .unwrap()
        .0;
    let model = MockModel::from_stream_turns([vec![
        MockStreamEvent::text(
            json!({
                "goal": "Complete database migration",
                "decisions_and_constraints": ["zero-downtime blue-green swap"],
                "progress": ["initial planning done"],
                "next_step": "draft migration script",
                "open_question": null
            })
            .to_string(),
        ),
        MockStreamEvent::stop_reason(StopReason::Stop),
        MockStreamEvent::final_response(TokenUsage {
            input_tokens: 120,
            output_tokens: 45,
            total_tokens: 165,
            ..Default::default()
        }),
    ]]);
    let budget = WindowBudget::resolve(8192, None, 1024, None).unwrap();
    turn_a1
        .prepare_window_with_control(
            &model,
            &mut history_a,
            Some("static system"),
            &[],
            &budget,
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            &crate::llm::providers::agent_loop::AgentRunControl::new(Default::default()),
            None,
        )
        .await
        .unwrap();

    // Verify Topic A's TopicRecord advanced checkpoint_pin and compacted_through_seq,
    // while Topic B's TopicRecord was NOT compacted.
    let updated_a = topics
        .get_topic("multi-topic", topic_a.topic_id)
        .unwrap()
        .unwrap();
    let updated_b = topics
        .get_topic("multi-topic", topic_b.topic_id)
        .unwrap()
        .unwrap();
    assert!(updated_a.checkpoint_pin.is_some());
    assert!(updated_a.compacted_through_seq > 0);
    assert!(updated_b.checkpoint_pin.is_none());
    assert_eq!(updated_b.compacted_through_seq, 0);

    // Restoring Topic A shows the TopicCheckpoint + cross-topic Fresh Tail (WITHOUT Topic B tool payload).
    let (restored_a, _) = coordinator
        .restore_turn_window_with_topic(
            &run_a1,
            Some(&miumiu_contracts::topic::TopicRouteDecision {
                focus_topic_id: topic_a.topic_id,
                referenced_topic_ids: vec![topic_b.topic_id],
                kind: miumiu_contracts::topic::TopicRouteKind::Continue,
                source: miumiu_contracts::topic::TopicRouteSource::ModelRouter,
            }),
        )
        .await
        .unwrap();
    let rendered_a = serde_json::to_string(&restored_a).unwrap();
    assert!(rendered_a.contains("Complete database migration"));
    assert!(rendered_a.contains("Frontend theme"));
    assert!(!rendered_a.contains("TOPIC_B_TOOL_PAYLOAD_"));

    // Restoring Topic B still has Topic B's full uncompacted turns and constraint.
    let (restored_b, _) = coordinator
        .restore_turn_window_with_topic(&run_b1, None)
        .await
        .unwrap();
    let rendered_b = serde_json::to_string(&restored_b).unwrap();
    assert!(rendered_b.contains("preserve high-contrast palette"));
    assert!(!rendered_b.contains("Complete database migration"));

    // Folded Topic A original remains losslessly searchable & readable via context search_history(topic_id=...).
    let store = coordinator
        .database
        .context(coordinator.access(Some(&run_a1), Actor::Assistant))
        .unwrap();
    let found = store
        .search_history(HistoryQuery {
            text: "blue-green swap".into(),
            session: Some("multi-topic".into()),
            topic_id: Some(topic_a.topic_id.to_string()),
            cursor: None,
            max_events: 50,
            max_bytes: 256 * 1024,
            limit: 10,
        })
        .unwrap();
    assert!(!found.matches.is_empty());
    let payload = store
        .read_payload(&found.matches[0].header.pin, 0, 8192)
        .unwrap();
    assert!(String::from_utf8_lossy(&payload.bytes).contains("zero-downtime blue-green swap"));

    // Verify shadow_planner records token delta telemetry comparing asymmetric window vs full window.
    coordinator.set_shadow_planner(true);
    let obs = turn_a1
        .observe_model_dispatch(1, Some("static system"), &restored_a, &[], 8192)
        .await
        .unwrap();
    assert!(obs.candidate_delta_tokens().is_some());
}

#[tokio::test]
async fn forking_session_preserves_topic_registry_history_and_tool_results() {
    let (_tmp, coordinator) = coordinator();
    let topics = crate::runtime::topic::TopicRegistry::new(coordinator.runtime.shared_state());
    coordinator.attach_topics(topics.clone());
    let features = standard_snapshot();

    coordinator
        .runtime
        .create_session_metadata("src-sess", "chat", Some("Source Chat".into()), None)
        .await
        .unwrap();

    let topic_a = topics
        .create_topic(
            "src-sess",
            "Auth refactor".into(),
            None,
            Some("/tmp/auth-ws".into()),
            miumiu_contracts::topic::TopicRouteSource::ColdStart,
        )
        .unwrap();

    // Turn 1 on Topic A with a tool call + result that would be dropped if only Fresh Tail survived.
    let run_1 = RunContext::chat("src-sess", &features).with_topic(Some(topic_a.topic_id));
    let mut rec_1 = ConversationTurnRecord::new(
        "src-sess",
        &run_1.run_id,
        RunKind::Chat,
        "Inspect token rotation config",
    );
    rec_1.topic_id = Some(topic_a.topic_id);
    let turn_1 = coordinator
        .begin_turn(
            run_1.clone(),
            vec![ChatContentPart::text("Inspect token rotation config")],
            rec_1,
            None,
        )
        .await
        .unwrap();
    let call_id = format!("{}:1:c1", run_1.run_id);
    turn_1
        .emit(AgentEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    turn_1
        .emit(AgentEvent::ToolStart {
            tool_call_id: call_id.clone(),
            tool_name: "read_file".into(),
            arguments: json!({"path": "rotation.toml"}),
            effect_contract: crate::tools::types::ToolEffectContract::read_only(),
        })
        .await
        .unwrap();
    turn_1
        .emit(AgentEvent::ToolEnd {
            tool_call_id: call_id.clone(),
            tool_name: "read_file".into(),
            success: true,
            outcome: crate::tools::types::ToolOutcome::Succeeded,
            result: "ROTATION_INTERVAL_HOURS=12".into(),
            error: None,
        })
        .await
        .unwrap();
    turn_1
        .finish_model_with_calls(
            &ModelMessage::Assistant {
                id: None,
                content: vec![miumiu_contracts::model::AssistantContent::ToolCall(
                    miumiu_contracts::model::ModelToolCall {
                        id: "c1".into(),
                        call_id: Some("c1".into()),
                        name: "read_file".into(),
                        arguments: json!({"path": "rotation.toml"}),
                    },
                )],
            },
            std::slice::from_ref(&call_id),
            None,
        )
        .await
        .unwrap();
    turn_1
        .finish_model(&ModelMessage::assistant("Rotation interval is currently 12 hours."))
        .await
        .unwrap();
    close_completed(&turn_1).await;

    // Add 7 more turns on Topic A so Turn 1 falls outside the 6-turn Fresh Tail window.
    let mut last_a_run_id = run_1.run_id.clone();
    for idx in 2..=8 {
        let run_i = RunContext::chat("src-sess", &features).with_topic(Some(topic_a.topic_id));
        last_a_run_id = run_i.run_id.clone();
        let mut rec_i = ConversationTurnRecord::new(
            "src-sess",
            &run_i.run_id,
            RunKind::Chat,
            format!("Follow-up step {idx}"),
        );
        rec_i.topic_id = Some(topic_a.topic_id);
        let turn_i = coordinator
            .begin_turn(
                run_i,
                vec![ChatContentPart::text(format!("Follow-up step {idx}"))],
                rec_i,
                None,
            )
            .await
            .unwrap();
        turn_i
            .finish_model(&ModelMessage::assistant(format!("Ack step {idx}")))
            .await
            .unwrap();
        close_completed(&turn_i).await;
    }

    // Fork the session up to `last_a_run_id`.
    let forked = coordinator
        .runtime
        .fork_session("src-sess", Some(&last_a_run_id), Some("Forked Auth".into()))
        .await
        .unwrap();
    let forked_snap = topics.list_topics(&forked.session_id).unwrap();
    assert_eq!(forked_snap.topics.len(), 1);
    let forked_topic = &forked_snap.topics[0];
    assert_ne!(forked_topic.topic_id, topic_a.topic_id);
    assert_eq!(forked_topic.title, "Auth refactor");
    assert_eq!(forked_topic.workspace_root.as_deref(), Some("/tmp/auth-ws"));
    assert_eq!(forked_snap.focus_topic_id, Some(forked_topic.topic_id));

    // Reply-to-item lookup also resolves copied turn items in the fork.
    let forked_turns = coordinator.conversation(&forked.session_id).await.unwrap();
    assert_eq!(forked_turns.len(), 8);
    // Every copied turn is closed in the fork, with its source's status.
    let forked_session = forked.session_id.clone();
    let open = coordinator
        .call(coordinator.access(None, Actor::System), move |store| store.open_turns(Some(&forked_session), None, 100))
        .await
        .unwrap();
    assert!(open.turns.is_empty());
    for turn in &forked_turns {
        match coordinator.turn_state(&forked.session_id, &turn.run_id).await.unwrap() {
            Some(TurnState::Closed(summary)) => assert_eq!(summary.outcome.status, TurnStatus::Completed),
            other => panic!("forked turn {} is not closed: {other:?}", turn.run_id),
        }
    }
    assert_copied_one_turn_at_a_time(&coordinator, &forked.session_id, &forked_turns).await;
    let first_item_id = &forked_turns[0].items[0].item_id;
    assert_eq!(
        topics.lookup_item_topic(&forked.session_id, first_item_id).unwrap(),
        Some(forked_topic.topic_id)
    );

    // Restoring the model window for a follow-up turn on the forked topic preserves
    // Turn 1's instruction AND its copied tool call/result (well beyond Fresh Tail).
    let followup_run =
        RunContext::chat(&forked.session_id, &features).with_topic(Some(forked_topic.topic_id));
    let (restored, _) = coordinator
        .restore_turn_window_with_topic(&followup_run, None)
        .await
        .unwrap();
    let rendered = serde_json::to_string(&restored).unwrap();
    assert!(
        rendered.contains("Inspect token rotation config"),
        "older pre-tail user turn must survive topic-filtered restoration after fork"
    );
    assert!(
        rendered.contains("ROTATION_INTERVAL_HOURS=12"),
        "copied tool call and tool result must survive topic-filtered restoration after fork"
    );
}

/// Every copied turn is closed, and closed before the next one opened: no two
/// were ever open at once in the fork.
async fn assert_copied_one_turn_at_a_time(
    coordinator: &Arc<ContextCoordinator>,
    session: &str,
    turns: &[ConversationTurnRecord],
) {
    let mut spans = Vec::new();
    for turn in turns {
        match coordinator.turn_state(session, &turn.run_id).await.unwrap() {
            Some(TurnState::Closed(summary)) => spans.push((summary.opened_sequence, summary.closed_sequence)),
            other => panic!("copied turn {} is not closed: {other:?}", turn.run_id),
        }
    }
    spans.sort();
    for pair in spans.windows(2) {
        assert!(pair[0].1 < pair[1].0, "copied turns overlap: {spans:?}");
    }
}

/// The model's text answer in a turn, recorded as the agent loop records it.
async fn answer(turn: &ContextTurn, step: usize, text: &str) {
    turn.start_model_draft(step, format!("{}:answer", turn.run.run_id)).await.unwrap();
    turn.stream_draft(AgentEvent::TextDelta { delta: text.into() }).await.unwrap();
    turn.finish_model(&ModelMessage::assistant(text)).await.unwrap();
}

/// A fork copies one whole turn at a time, also where the source wrote other
/// records between a turn's own: a receipt presented while a turn's call ran,
/// and a step input recovered after its turn closed and a later turn ran.
/// Neither is a turn that waits for another to close.
#[tokio::test]
async fn a_fork_copies_each_turn_whole_before_opening_the_next() {
    use crate::harness::inbox::{Delivery, InputKind, InputReceipt, Projection};
    use crate::runtime::conversation::NoticeLevel;
    use crate::tools::types::ToolOutcome as CallOutcome;
    let (_tmp, coordinator) = coordinator();
    coordinator
        .runtime
        .create_session_metadata("interleaved", "chat", Some("Interleaved".into()), None)
        .await
        .unwrap();
    let first = turn(&coordinator, "interleaved").await;
    let call_id = format!("{}:1:c1", first.run.run_id);
    first.emit(AgentEvent::TurnStart { turn: 1 }).await.unwrap();
    first
        .emit(AgentEvent::ToolStart {
            tool_call_id: call_id.clone(),
            tool_name: "read_file".into(),
            arguments: json!({"path": "notes.md"}),
            effect_contract: ToolEffectContract::read_only(),
        })
        .await
        .unwrap();
    let mut receipt = ConversationTurnRecord::new("interleaved", "receipt-1", RunKind::Task, "");
    receipt.status = ConversationStatus::Completed;
    receipt.items[0].content =
        ConversationItemContent::Notice { level: NoticeLevel::Info, text: "WORK ACCEPTED".into() };
    coordinator.present_receipt(&receipt, Vec::new()).await.unwrap();
    first
        .emit(AgentEvent::ToolEnd {
            tool_call_id: call_id.clone(),
            tool_name: "read_file".into(),
            success: true,
            outcome: CallOutcome::Succeeded,
            result: "NOTES BODY".into(),
            error: None,
        })
        .await
        .unwrap();
    first
        .finish_model_with_calls(
            &ModelMessage::Assistant {
                id: None,
                content: vec![AssistantContent::ToolCall(miumiu_contracts::model::ModelToolCall {
                    id: "c1".into(),
                    call_id: Some("c1".into()),
                    name: "read_file".into(),
                    arguments: json!({"path": "notes.md"}),
                })],
            },
            std::slice::from_ref(&call_id),
            None,
        )
        .await
        .unwrap();
    answer(&first, 2, "first answer").await;
    close_completed(&first).await;
    let second = turn(&coordinator, "interleaved").await;
    answer(&second, 1, "second answer").await;
    close_completed(&second).await;
    let steer = InputReceipt {
        session_id: "interleaved".into(),
        message_id: "m-1".into(),
        request_id: "r-1".into(),
        sequence: 7,
        kind: InputKind::Steer,
        delivery: Delivery::Step { run_id: first.run.run_id.clone(), step: 1 },
        topic_id: None,
    };
    let projection = Projection::new(&first.run, &steer, &[ChatContentPart::text("LATE STEER TEXT")]);
    coordinator.write_step_input(&projection).await.unwrap();

    let forked = coordinator.runtime.fork_session("interleaved", None, None).await.unwrap();
    let turns = coordinator.conversation(&forked.session_id).await.unwrap();
    let shown: Vec<String> = turns.iter().map(|turn| serde_json::to_string(turn).unwrap()).collect();
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert!(shown[0].contains("first answer") && shown[0].contains("LATE STEER TEXT"), "{}", shown[0]);
    assert!(shown[1].contains("WORK ACCEPTED"), "{}", shown[1]);
    assert!(shown[2].contains("second answer"), "{}", shown[2]);
    assert!(turns.iter().all(|turn| turn.status == ConversationStatus::Completed));
    assert_copied_one_turn_at_a_time(&coordinator, &forked.session_id, &turns).await;
    // The copied call keeps its own result: its turn was still open when the
    // result was copied, so its close had nothing left to settle.
    let (session, copied_run) = (forked.session_id.clone(), turns[0].run_id.clone());
    let calls = coordinator
        .call(coordinator.access(None, Actor::System), move |store| store.turn_calls(&session, &copied_run, None, 10))
        .await
        .unwrap();
    assert!(matches!(
        calls.calls.as_slice(),
        [call] if call.result.as_ref().is_some_and(|result| result.payload.bytes > 0
            && matches!(result.history.as_ref().unwrap().kind, HistoryKind::ToolResult { outcome: ToolOutcome::Succeeded, .. }))
    ));
    let window = serde_json::to_string(&coordinator.restore_window(&forked.session_id).await.unwrap()).unwrap();
    assert!(window.contains("NOTES BODY") && window.contains("LATE STEER TEXT"), "{window}");
}

#[tokio::test]
async fn an_expired_session_reads_as_empty_and_stays_a_source_elsewhere() {
    let (_tmp, coordinator) = coordinator();
    let idle = turn(&coordinator, "idle").await;
    emit_assistant(&idle, "remembered-answer").await;
    finish(&idle).await;
    let reader = coordinator.session_reader("idle").await.unwrap();
    let shown = |turns: &Vec<ConversationTurnRecord>| serde_json::to_string(turns).unwrap();
    assert!(shown(&coordinator.conversation("idle").await.unwrap()).contains("remembered-answer"));
    let live = turn(&coordinator, "live").await;
    live.add_context_sources(vec![idle.user.pin.clone()]).await.unwrap();

    let store = coordinator.database.context(coordinator.access(None, Actor::System)).unwrap();
    store.expire_session("idle").unwrap();
    assert!(!reader.current().await.unwrap());
    assert!(!shown(&coordinator.conversation("idle").await.unwrap()).contains("remembered-answer"));
    // The expired original keeps its source edge: purging its session later still reaches this turn.
    live.retain_available_sources().await.unwrap();
    assert_eq!(live.context_sources().await, vec![idle.user.pin.clone()]);
    finish(&live).await;
}

/// A turn's call gives the arguments it was made with only while its start
/// can be read whole: once a source of it is purged, or its session
/// expires, it gives none rather than failing the read.
#[cfg(feature = "feature-work")]
#[tokio::test]
async fn a_call_gives_its_arguments_only_while_its_start_can_be_read() {
    let (_tmp, coordinator) = coordinator();
    let arguments = |session: &str, run: &str, call: &str| {
        let store = coordinator.database.context(coordinator.access(None, Actor::System)).unwrap();
        turn_call_arguments(&store, session, run, call).unwrap()
    };
    let start = |id: &str| AgentEvent::ToolStart {
        tool_name: "echo".into(), tool_call_id: id.into(), arguments: json!({"id": id}),
        effect_contract: ToolEffectContract::default(),
    };
    let end = |id: &str| AgentEvent::ToolEnd {
        tool_name: "echo".into(), tool_call_id: id.into(), result: "done".into(), success: true,
        outcome: crate::tools::types::ToolOutcome::Succeeded, error: None,
    };

    // The call takes the assistant text before it as a source.
    let purged = turn(&coordinator, "purged-source").await;
    let source = emit_assistant(&purged, "erase").await;
    purged.emit(start("orphan")).await.unwrap();
    assert_eq!(arguments("purged-source", &purged.run.run_id, "orphan"), Some(json!({"id": "orphan"})));
    coordinator.database.context(coordinator.access(None, Actor::User)).unwrap().purge(OperationId::new(), source).unwrap();
    assert_eq!(arguments("purged-source", &purged.run.run_id, "orphan"), None);

    let idle = turn(&coordinator, "idle").await;
    emit_assistant(&idle, "calling").await;
    idle.emit(start("kept")).await.unwrap();
    idle.emit(end("kept")).await.unwrap();
    finish(&idle).await;
    assert_eq!(arguments("idle", &idle.run.run_id, "kept"), Some(json!({"id": "kept"})));
    coordinator.database.context(coordinator.access(None, Actor::System)).unwrap().expire_session("idle").unwrap();
    assert_eq!(arguments("idle", &idle.run.run_id, "kept"), None);
    assert_eq!(arguments("idle", &idle.run.run_id, "never-made"), None);
}
