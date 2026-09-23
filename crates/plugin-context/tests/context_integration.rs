//! Context integration tests, migrated from the root crate
//! `src/runtime/context/tests.rs` (Phase 7c, task C3).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use miumiu_contracts::features::{
    standard_snapshot, worker_snapshot, FeatureId, FeatureScopeId, WORKSPACE_READ,
};
use miumiu_contracts::llm::{AgentEvent, ChatContentPart, ImageSource, StopReason, TokenUsage};
use miumiu_core::{FeatureInstanceId, RunContext, RunKind};
use miumiu_storage_contracts::conversation::{ConversationItemContent, ConversationStatus};
use miumiu_storage_contracts::{ConversationEvent, ConversationTurnRecord};
use mmdb::context::{
    ActionCondition, ActionDefinition, ActionExecution, ActionInvocation, ActionStatus,
    ContextAccess, ContextError, ContextQuery, HistoryInput, HistoryKind, InformationKind,
    MessageStatus, ObjectInput, PropertyDefinition, PropertyType, RecallBudget, RecordBody,
    RecordHeader, RecordPin, ToolOutcome, TypeDefinition, TypeKind, WriteReceipt,
};
use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope};
use mmdb::{StateMutation, StateStore};
use plugin_context::bounded_tool_output;
use plugin_context::{
    operation_id, ActionArgument, ActionBinding, ContextCoordinator, ContextTurn, HistoryIntent,
    UserHistory, WindowBudget, NS_PENDING, OWNER,
};
use plugin_llm::agent_loop::{
    run_agent_with_model, AgentRunControl, AgentRunParams, NonReplayableAgentError,
};
use plugin_store::RuntimeStore;
use plugin_tools::registry::ToolRegistry;
use plugin_tools::types::{
    MemoryExposureContract, Tool, ToolEffectContract, ToolHandler, ToolInvocationContext,
};
use rig_core::completion::{
    AssistantContent, CompletionError, CompletionModel, CompletionRequest, CompletionResponse,
    Message,
};
use rig_core::message::UserContent;
use rig_core::streaming::StreamingCompletionResponse;
use rig_core::test_utils::{MockCompletionModel, MockResponse, MockStreamEvent};
use serde_json::Value;
use tokio::sync::broadcast;

fn coordinator() -> (tempfile::TempDir, Arc<ContextCoordinator>) {
    let tmp = tempfile::tempdir().unwrap();
    let database = Arc::new(MemoryDatabase::create_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    (tmp, ContextCoordinator::new(database, runtime).unwrap())
}

#[test]
fn live_quality_context_schema_requires_operation_parameters() {
    let (_tmp, coordinator) = coordinator();
    let schema = coordinator.tool().input_schema;
    let validator = jsonschema::validator_for(&schema).unwrap();
    for command in [
        "inspect",
        "read",
        "save_note",
        "define_type",
        "find_type",
        "list_types",
        "save",
        "revise",
        "relate",
        "revise_relation",
        "relations",
        "recall",
        "search_history",
        "history",
        "define_action",
        "revise_action",
        "find_action",
        "actions_for",
    ] {
        assert!(
            !validator.is_valid(&serde_json::json!({"request":{"command":command}})),
            "{command} must expose and require its arguments to the model"
        );
    }
    let pin = serde_json::json!({"record":{"era":"01M225C4A9MSCM96VQ3ZN38QN6","owner":"local-user","kind":"history","id":"01M225C64H2AD6P9Z5ZMD9YJ09"},"revision":1});
    assert!(validator.is_valid(&serde_json::json!({"request":{"command":"inspect","pin":pin}})));
    assert!(validator.is_valid(&serde_json::json!({"request":{"command":"save_note","text":"Research finding","title":null,"sources":[pin]}})));
    let operations = schema["properties"]["request"]["anyOf"].as_array().unwrap();
    assert!(operations
        .iter()
        .any(|op| op["properties"]["pin"].is_object()));
    assert!(operations
        .iter()
        .any(|op| op["properties"]["query"].is_object()));
}

async fn turn(coordinator: &Arc<ContextCoordinator>, session: &str) -> Arc<ContextTurn> {
    let run = RunContext::chat(session, &standard_snapshot());
    let record =
        ConversationTurnRecord::new(session, &run.run_id, RunKind::Chat, "complete the research");
    coordinator
        .begin_turn(
            run,
            vec![ChatContentPart::text("complete the research")],
            record,
            None,
        )
        .await
        .unwrap()
}

async fn history(coordinator: &ContextCoordinator, session: &str) -> Vec<RecordHeader> {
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

struct Echo {
    calls: Arc<AtomicUsize>,
    bytes: usize,
}

#[async_trait::async_trait]
impl ToolHandler for Echo {
    async fn execute(
        &self,
        input: &Value,
        _invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(serde_json::json!({ "input": input, "original": "完整原文abc".repeat(self.bytes / 15) }))
    }
}

struct TestRegistry {
    registry: Arc<ToolRegistry>,
    registrations: std::sync::Mutex<
        std::collections::HashMap<String, plugin_tools::registry::ToolRegistration>,
    >,
}

impl std::ops::Deref for TestRegistry {
    type Target = Arc<ToolRegistry>;
    fn deref(&self) -> &Self::Target {
        &self.registry
    }
}

impl TestRegistry {
    fn get(&self, name: &str) -> Option<Tool> {
        self.registry
            .snapshot(FeatureScopeId::GLOBAL, &standard_snapshot())
            .get(name)
    }

    fn register_shared(&self, tool: Tool) {
        let name = tool.name.clone();
        let lease = self.registry.replace_scoped(FeatureScopeId::GLOBAL, tool);
        self.registrations.lock().unwrap().insert(name, lease);
    }

    async fn execute(
        &self,
        name: &str,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<plugin_tools::types::ToolResult> {
        self.registry
            .snapshot(FeatureScopeId::GLOBAL, &standard_snapshot())
            .execute(name, input, invocation)
            .await
    }
}

fn registry(bytes: usize, calls: Arc<AtomicUsize>) -> TestRegistry {
    let registry = TestRegistry {
        registry: Arc::new(ToolRegistry::new()),
        registrations: Default::default(),
    };
    registry.register_shared(Tool {
        name: "echo".into(),
        description: "return the evidence".into(),
        input_schema: serde_json::json!({ "type": "object" }),
        output_schema: serde_json::json!({}),
        feature: FeatureId::new(WORKSPACE_READ).unwrap(),
        effect: ToolEffectContract::read_only(),
        memory_exposure: MemoryExposureContract::none(),
        handler: Arc::new(Echo { calls, bytes }),
    });
    registry
}

fn params(
    turn: Arc<ContextTurn>,
    registry: &TestRegistry,
    events: broadcast::Sender<AgentEvent>,
    budget: u32,
) -> AgentRunParams {
    AgentRunParams {
        model_id: "test-model".into(),
        provider_id: "test-provider".into(),
        system_prompt: Some("Complete the research task. Do not repeat unknown effects.".into()),
        history: Vec::new(),
        prompt: Message::user("complete the research"),
        canonical_prompt: Message::user("complete the research"),
        registry: registry.registry.clone(),
        control: Arc::new(AgentRunControl::new(
            miumiu_contracts::llm::AgentRunBudget {
                max_model_iterations: std::num::NonZeroUsize::new(16),
                ..Default::default()
            },
        )),
        max_context_messages: 48,
        max_context_tokens: None,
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
        explicit_context_budget: None,
        shadow_planner_enabled: false,
        shadow_sink: None,
    }
}

async fn finish(turn: &ContextTurn) {
    turn.emit(AgentEvent::Done {
        stop_reason: StopReason::Stop,
        usage: TokenUsage::default(),
    })
    .await
    .unwrap();
    let (record, _) = turn.projected_turn().await;
    turn.coordinator
        .runtime
        .upsert_conversation_turn(&record)
        .await
        .unwrap();
}

#[tokio::test]
async fn lost_ack_replays_one_original_and_does_not_execute_anything() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("lost-ack", &standard_snapshot());
    let record = ConversationTurnRecord::new("lost-ack", &run.run_id, RunKind::Chat, "exact input");
    coordinator.test_set_fail_ack(true);
    assert!(coordinator
        .begin_turn(
            run.clone(),
            vec![ChatContentPart::text("exact input")],
            record.clone(),
            None
        )
        .await
        .is_err());
    assert_eq!(coordinator.recover_pending().await.unwrap(), 1);
    let recovered = coordinator
        .begin_turn(
            run,
            vec![ChatContentPart::text("exact input")],
            record,
            None,
        )
        .await
        .unwrap();
    let entries = history(&coordinator, "lost-ack").await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].pin, recovered.user.pin);
    assert!(coordinator
        .state
        .scan_prefix(NS_PENDING, [], 10)
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn startup_rebuilds_tool_receipts_without_a_runtime_session_projection() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("native-only-session", &standard_snapshot());
    for id in ["finished-call", "interrupted-call"] {
        let start = AgentEvent::ToolStart {
            tool_name: "echo".into(),
            tool_call_id: id.into(),
            arguments: serde_json::json!({"id":id}),
            effect_contract: ToolEffectContract::default(),
            memory_exposure: MemoryExposureContract::none(),
        };
        coordinator
            .append(
                &run,
                format!("{}:tool:{id}:call", run.run_id),
                HistoryKind::ToolCall {
                    message_id: None,
                    call_id: id.into(),
                    tool_name: "echo".into(),
                },
                serde_json::to_value(start).unwrap(),
            )
            .await
            .unwrap();
    }
    let end = AgentEvent::ToolEnd {
        tool_name: "echo".into(),
        tool_call_id: "finished-call".into(),
        result: "retained original".into(),
        success: true,
        outcome: plugin_tools::types::ToolOutcome::Succeeded,
        error: None,
    };
    coordinator
        .append(
            &run,
            format!("{}:tool:finished-call:result", run.run_id),
            HistoryKind::ToolResult {
                call_id: "finished-call".into(),
                outcome: ToolOutcome::Succeeded,
            },
            serde_json::to_value(end).unwrap(),
        )
        .await
        .unwrap();
    assert!(coordinator
        .runtime
        .list_chat_sessions(10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 1);
    let finished = coordinator
        .runtime
        .get_tool_call("finished-call")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.result_json.as_deref(), Some("retained original"));
    let interrupted = coordinator
        .runtime
        .get_tool_call("interrupted-call")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        interrupted.outcome,
        Some(plugin_tools::types::ToolOutcome::EffectUnknown)
    );
    assert_eq!(history(&coordinator, &run.thread_id).await.len(), 4);
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 0);
    assert_eq!(
        coordinator
            .runtime
            .get_tool_call("finished-call")
            .await
            .unwrap()
            .unwrap()
            .completed_at_ts,
        finished.completed_at_ts
    );
    assert_eq!(history(&coordinator, &run.thread_id).await.len(), 4);
}

#[tokio::test]
async fn actual_output_cap_reports_truncation_and_restore_counts_tool_results() {
    use rig_core::completion::Usage;
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "bounded-output").await;
    let mut usage = Usage::new();
    usage.output_tokens = 4096;
    let mut turns = (0..6)
        .map(|i| {
            vec![
                MockStreamEvent::tool_call(
                    format!("read-{i}"),
                    "echo",
                    serde_json::json!({"index":i}),
                ),
                MockStreamEvent::final_response_with_default_usage(),
            ]
        })
        .collect::<Vec<_>>();
    turns.push(vec![
        MockStreamEvent::text("output cut at the request limit"),
        MockStreamEvent::final_response(usage),
    ]);
    let model = MockCompletionModel::from_stream_turns(turns);
    let (events, _) = broadcast::channel(8);
    let tools = registry(6000, Arc::new(AtomicUsize::new(0)));
    let mut request = params(active.clone(), &tools, events, 131072);
    request.model_output_limit = 8192;
    let result = run_agent_with_model(model, request).await.unwrap();
    assert_eq!(result.stop_reason, StopReason::Length);
    finish(&active).await;
    let restored = coordinator
        .restore_available_window("bounded-output", 8192, None)
        .await
        .unwrap();
    assert!(serde_json::to_vec(&restored).unwrap().len() <= 8192);
    assert!(serde_json::to_string(&restored)
        .unwrap()
        .contains("output cut at the request limit"));
    assert_protocol(restored.iter());
}

#[tokio::test]
async fn terminal_source_pages_preserve_cross_page_chinese_characters() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("text-pages", &standard_snapshot());
    let value = serde_json::json!({"text":"完整原文😀".repeat(1600)});
    let original = coordinator
        .append(
            &run,
            "utf8-pages".into(),
            HistoryKind::Notice,
            value.clone(),
        )
        .await
        .unwrap();
    let mut offset = 0;
    let mut text = String::new();
    loop {
        let page = coordinator
            .read_source_text(
                "text-pages",
                original.history_sequence.unwrap(),
                offset,
                8192,
            )
            .await
            .unwrap();
        assert!(!page.text.contains('\u{fffd}'));
        text.push_str(&page.text);
        match page.next_offset {
            Some(next) => {
                assert!(next > offset);
                offset = next;
            }
            None => break,
        }
    }
    assert_eq!(text, value.to_string());
}

#[tokio::test]
async fn live_quality_context_read_returns_text_with_exact_utf8_continuation() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("model-text-pages", &standard_snapshot());
    let original = serde_json::json!({"text":"证据😀跨页详情".repeat(50)});
    let receipt = coordinator
        .append(
            &run,
            "raw-source".into(),
            HistoryKind::Notice,
            original.clone(),
        )
        .await
        .unwrap();
    let tool = coordinator.tool();
    let invocation = ToolInvocationContext::global(&standard_snapshot())
        .with_run(run)
        .with_invocation_id("read-original");
    let mut offset = 0;
    let mut restored = String::new();
    loop {
        let result = tool.handler.execute(&serde_json::json!({"request":{"command":"read","pin":receipt.pin,"offset":offset,"limit":31}}),&invocation).await.unwrap();
        let text = result["text"]
            .as_str()
            .expect("model history reads must return readable text, not numeric bytes");
        assert!(!text.contains('\u{fffd}'));
        assert_eq!(result["offset"], offset);
        restored.push_str(text);
        match result["next_offset"].as_u64() {
            Some(next) => {
                assert_eq!(next, offset + text.len() as u64);
                offset = next;
            }
            None => break,
        }
    }
    assert_eq!(restored, serde_json::to_string(&original).unwrap());
}

#[test]
fn live_quality_budgeted_text_pages_do_not_skip_unseen_source_bytes() {
    let source = "原始证据😀\n\"quote\"\\".repeat(400);
    let pin = serde_json::json!({"record":{"era":"01M225C4A9MSCM96VQ3ZN38QN6","owner":"local-user","kind":"history","id":"01M225C64H2AD6P9Z5ZMD9YJ09"},"revision":1});
    let mut offset = 0;
    let mut restored = String::new();
    loop {
        let page = serde_json::json!({"source":pin,"result":{"pin":pin,"text":&source[offset..],"offset":offset,"next_offset":null,"total_bytes":source.len()}});
        let bounded = bounded_tool_output(&page.to_string(), 900);
        assert!(bounded.len() <= 900);
        let value: Value = serde_json::from_str(&bounded).unwrap();
        assert_eq!(value["source"], pin);
        assert_eq!(value["result"]["pin"], pin);
        let text = value["result"]["text"].as_str().unwrap();
        restored.push_str(text);
        match value["result"]["next_offset"].as_u64() {
            Some(next) => {
                assert_eq!(next as usize, offset + text.len());
                assert!(next as usize > offset);
                offset = next as usize;
            }
            None => break,
        }
    }
    assert_eq!(restored, source);
}

#[tokio::test]
async fn unavailable_interrupted_call_settles_without_recreating_its_history() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "purged-orphan").await;
    active
        .emit(AgentEvent::TurnStart { turn: 0 })
        .await
        .unwrap();
    active
        .emit(AgentEvent::TextDelta {
            delta: "erase this source".into(),
        })
        .await
        .unwrap();
    active
        .finish_model(&Message::assistant("erase this source"))
        .await
        .unwrap();
    active
        .emit(AgentEvent::ToolStart {
            tool_name: "echo".into(),
            tool_call_id: "orphan".into(),
            arguments: serde_json::json!({"x":1}),
            effect_contract: ToolEffectContract::default(),
            memory_exposure: MemoryExposureContract::none(),
        })
        .await
        .unwrap();
    let headers = history(&coordinator, "purged-orphan").await;
    let source = headers
        .iter()
        .find(|header| {
            matches!(
                header.history.as_ref().unwrap().kind,
                HistoryKind::AssistantFragment { .. }
            )
        })
        .unwrap()
        .pin
        .clone();
    coordinator
        .database
        .context(coordinator.access(None, Actor::User))
        .unwrap()
        .purge(OperationId::new(), source)
        .unwrap();
    let pending = HistoryIntent {
        era: coordinator.database.era_id(),
        access: coordinator.access(Some(&active.run), Actor::System),
        operation: OperationId::new(),
        input: HistoryInput {
            sources: Vec::new(),
            session: active.run.thread_id.clone(),
            event_id: "orphan:invalid-recovery-result".into(),
            scope: Scope::Personal,
            kind: HistoryKind::ToolResult {
                call_id: "orphan".into(),
                outcome: ToolOutcome::EffectUnknown,
            },
            media_type: "application/json".into(),
            occurred_at_ms: 1,
            expected_sequence: None,
        },
        payload: "null".into(),
    };
    coordinator
        .state
        .put(
            NS_PENDING,
            pending.operation.to_string(),
            serde_json::to_value(pending).unwrap(),
        )
        .unwrap();
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 1);
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 0);
    let call = coordinator
        .runtime
        .get_tool_call("orphan")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        call.outcome,
        Some(plugin_tools::types::ToolOutcome::EffectUnknown)
    );
    assert_eq!(
        history(&coordinator, "purged-orphan").await.len(),
        headers.len()
    );
    assert!(coordinator
        .state
        .scan_prefix(NS_PENDING, [], 100)
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn rejected_dependency_depth_does_not_poison_storage_recovery() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("dependency-budget", &standard_snapshot());
    let mut pin = coordinator
        .append(&run, "chain-0".into(), HistoryKind::Notice, Value::Null)
        .await
        .unwrap()
        .pin;
    for depth in 1..=32 {
        pin = coordinator
            .append_with_sources(
                &run,
                format!("chain-{depth}"),
                HistoryKind::Notice,
                Value::Null,
                vec![pin],
            )
            .await
            .unwrap()
            .pin;
    }
    let error = coordinator
        .append_with_sources(
            &run,
            "chain-rejected".into(),
            HistoryKind::Notice,
            Value::Null,
            vec![pin.clone()],
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ContextError>(),
        Some(ContextError::BudgetExceeded)
    ));
    assert!(coordinator
        .state
        .scan_prefix(NS_PENDING, [], 100)
        .unwrap()
        .is_empty());
    let pending = HistoryIntent {
        era: coordinator.database.era_id(),
        access: coordinator.access(Some(&run), Actor::System),
        operation: OperationId::new(),
        input: HistoryInput {
            sources: vec![pin],
            session: run.thread_id.clone(),
            event_id: "pending-depth-rejected".into(),
            scope: Scope::Personal,
            kind: HistoryKind::Notice,
            media_type: "application/json".into(),
            occurred_at_ms: 1,
            expected_sequence: None,
        },
        payload: "null".into(),
    };
    coordinator
        .state
        .put(
            NS_PENDING,
            pending.operation.to_string(),
            serde_json::to_value(pending).unwrap(),
        )
        .unwrap();
    assert_eq!(coordinator.recover_pending().await.unwrap(), 1);
    assert!(coordinator
        .state
        .scan_prefix(NS_PENDING, [], 100)
        .unwrap()
        .is_empty());
    assert_eq!(history(&coordinator, &run.thread_id).await.len(), 33);
    let other = RunContext::chat("unrelated-session", &standard_snapshot());
    assert_eq!(
        coordinator
            .append(
                &other,
                "unrelated-original".into(),
                HistoryKind::Notice,
                Value::Null
            )
            .await
            .unwrap()
            .history_sequence,
        Some(1)
    );
}

#[tokio::test]
async fn dependency_budget_does_not_block_interrupted_call_settlement() {
    let (_tmp, coordinator) = coordinator();
    let run = RunContext::chat("orphan-at-source-bound", &standard_snapshot());
    let mut source = coordinator
        .append(&run, "orphan-root".into(), HistoryKind::Notice, Value::Null)
        .await
        .unwrap()
        .pin;
    for depth in 1..=31 {
        source = coordinator
            .append_with_sources(
                &run,
                format!("orphan-depth-{depth}"),
                HistoryKind::Notice,
                Value::Null,
                vec![source],
            )
            .await
            .unwrap()
            .pin;
    }
    let start = AgentEvent::ToolStart {
        tool_name: "echo".into(),
        tool_call_id: "deep-orphan".into(),
        arguments: serde_json::json!({}),
        effect_contract: ToolEffectContract::default(),
        memory_exposure: MemoryExposureContract::none(),
    };
    let call = coordinator
        .append_with_sources(
            &run,
            "deep-orphan:call".into(),
            HistoryKind::ToolCall {
                message_id: None,
                call_id: "deep-orphan".into(),
                tool_name: "echo".into(),
            },
            serde_json::to_value(start).unwrap(),
            vec![source],
        )
        .await
        .unwrap();
    assert!(coordinator.read_payload(call.pin, 0, 1).await.is_ok());
    let count = history(&coordinator, &run.thread_id).await.len();
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 1);
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 0);
    let settled = coordinator
        .runtime
        .get_tool_call("deep-orphan")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        settled.outcome,
        Some(plugin_tools::types::ToolOutcome::EffectUnknown)
    );
    assert_eq!(history(&coordinator, &run.thread_id).await.len(), count);
    assert!(coordinator
        .state
        .scan_prefix(NS_PENDING, [], 100)
        .unwrap()
        .is_empty());
}

struct NestedCheckpoint {
    coordinator: Arc<ContextCoordinator>,
    child: Arc<std::sync::Mutex<Option<RunContext>>>,
}

#[async_trait::async_trait]
impl ToolHandler for NestedCheckpoint {
    async fn execute(
        &self,
        _: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let run = invocation
            .run
            .as_ref()
            .unwrap()
            .child(RunKind::Subagent, &standard_snapshot());
        *self.child.lock().unwrap() = Some(run.clone());
        let record = ConversationTurnRecord::new(
            &run.thread_id,
            &run.run_id,
            RunKind::Subagent,
            "child-only-instruction",
        );
        let child = self
            .coordinator
            .begin_turn(
                run,
                vec![ChatContentPart::text("child-only-instruction")],
                record,
                None,
            )
            .await?;
        child.emit(AgentEvent::TurnStart { turn: 0 }).await?;
        child
            .emit(AgentEvent::TextDelta {
                delta: "child-only-progress".into(),
            })
            .await?;
        child
            .finish_model(&Message::assistant("child-only-progress"))
            .await?;
        finish(&child).await;
        child
            .save_checkpoint(
                plugin_context::window::CheckpointSummary {
                    goal: "child-only-goal".into(),
                    constraints: vec![],
                    progress: vec!["child-only-progress".into()],
                    next_step: "child-only-next".into(),
                },
                child.checkpoint_anchor().await?,
            )
            .await?;
        let overlapping = turn(&self.coordinator, &child.run.thread_id).await;
        finish(&overlapping).await;
        Ok(serde_json::json!({"result":"parent-known-result"}))
    }
}

#[tokio::test]
async fn child_checkpoints_and_interleaved_users_preserve_parent_tool_pairs_after_reopen() {
    let (tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "nested-checkpoints").await;
    let child_run = Arc::new(std::sync::Mutex::new(None));
    let registry = registry(32, Arc::new(AtomicUsize::new(0)));
    let mut nested = registry.get("echo").unwrap();
    nested.handler = Arc::new(NestedCheckpoint {
        coordinator: coordinator.clone(),
        child: child_run.clone(),
    });
    registry.register_shared(nested);
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call("nested-read", "echo", serde_json::json!({})),
            MockStreamEvent::final_response_with_default_usage(),
        ],
        vec![
            MockStreamEvent::text("parent research complete"),
            MockStreamEvent::final_response_with_default_usage(),
        ],
    ]);
    let (events, _) = broadcast::channel(8);
    run_agent_with_model(model, params(active.clone(), &registry, events, 32768))
        .await
        .unwrap();
    finish(&active).await;
    let child = child_run.lock().unwrap().clone().unwrap();
    let original_count = history(&coordinator, &active.run.thread_id).await.len();
    drop(active);
    drop(registry);
    drop(coordinator);
    let database = Arc::new(MemoryDatabase::open_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    let recovered = ContextCoordinator::new(database, runtime).unwrap();
    let restored = recovered
        .restore_window("nested-checkpoints")
        .await
        .unwrap();
    assert_protocol(restored.iter());
    let text = serde_json::to_string(&restored).unwrap();
    assert!(
        text.contains("complete the research")
            && text.contains("parent-known-result")
            && text.contains("parent research complete")
    );
    assert!(
        !text.contains("child-only-") && !text.contains("effect_unknown"),
        "{text}"
    );
    let child_window = recovered
        .restore_turn_window_at_epoch(&child)
        .await
        .unwrap()
        .0;
    assert!(serde_json::to_string(&child_window)
        .unwrap()
        .contains("child-only-goal"));
    assert_eq!(
        history(&recovered, "nested-checkpoints").await.len(),
        original_count
    );
}

#[tokio::test]
async fn copied_context_output_and_subsequent_model_text_follow_source_purge() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "copied-context").await;
    let store = coordinator
        .database
        .context(coordinator.access(Some(&active.run), Actor::System))
        .unwrap();
    let kind = store
        .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
        .unwrap()
        .pin;
    let source = store
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: kind,
                scope: Scope::Personal,
                properties: std::collections::BTreeMap::from([(
                    "text".into(),
                    serde_json::json!("private-derived-text"),
                )]),
                sources: vec![active.user.pin.clone()],
                information: InformationKind::Inference,
                temporal: mmdb::native_memory::TemporalFacts::observed_at(1),
            },
        )
        .unwrap()
        .pin;
    let registry = registry(32, Arc::new(AtomicUsize::new(0)));
    registry.register_shared(coordinator.tool());
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call(
                "inspect-source",
                "context",
                serde_json::json!({"request":{"command":"inspect","pin":source}}),
            ),
            MockStreamEvent::final_response_with_default_usage(),
        ],
        vec![
            MockStreamEvent::text("private-derived-text"),
            MockStreamEvent::final_response_with_default_usage(),
        ],
    ]);
    let (events, _) = broadcast::channel(8);
    run_agent_with_model(model, params(active.clone(), &registry, events, 32768))
        .await
        .unwrap();
    finish(&active).await;
    let copied = history(&coordinator, "copied-context")
        .await
        .into_iter()
        .find(|header| {
            matches!(
                header.history.as_ref().unwrap().kind,
                HistoryKind::ToolResult { .. }
            )
        })
        .unwrap();
    assert!(copied.sources.contains(&source));
    coordinator
        .database
        .context(coordinator.access(None, Actor::User))
        .unwrap()
        .purge(OperationId::new(), source)
        .unwrap();
    assert!(coordinator.read_payload(copied.pin, 0, 100).await.is_err());
    assert!(
        !serde_json::to_string(&coordinator.restore_window("copied-context").await.unwrap())
            .unwrap()
            .contains("private-derived-text")
    );
}

#[tokio::test]
async fn inspected_context_revision_commits_its_result_and_reopens_without_replay() {
    use plugin_tools::rig_bridge::MiumiuTool;
    use rig_core::tool::ToolDyn;
    let (tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "inspect-then-revise").await;
    let store = coordinator
        .database
        .context(coordinator.access(Some(&active.run), Actor::System))
        .unwrap();
    let kind = store
        .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
        .unwrap()
        .pin;
    let mut input = ObjectInput {
        type_pin: kind,
        scope: Scope::Personal,
        properties: std::collections::BTreeMap::from([(
            "text".into(),
            serde_json::json!("old decision"),
        )]),
        sources: vec![active.user.pin.clone()],
        information: InformationKind::Inference,
        temporal: mmdb::native_memory::TemporalFacts::observed_at(1),
    };
    let old = store
        .save_object(OperationId::new(), input.clone())
        .unwrap()
        .pin;
    let registry = registry(32, Arc::new(AtomicUsize::new(0)));
    let tool = coordinator.tool();
    registry.register_shared(tool.clone());
    let inspect = MiumiuTool::new(
        registry.snapshot(FeatureScopeId::GLOBAL, &standard_snapshot()),
        &tool,
    )
    .with_context(active.clone())
    .with_run_context(active.run.clone())
    .with_call_id("inspect-old".into());
    inspect
        .call(serde_json::json!({"request":{"command":"inspect","pin":old}}).to_string())
        .await
        .unwrap();
    input
        .properties
        .insert("text".into(), serde_json::json!("new decision"));
    let revise = MiumiuTool::new(
        registry.snapshot(FeatureScopeId::GLOBAL, &standard_snapshot()),
        &tool,
    )
    .with_context(active.clone())
    .with_run_context(active.run.clone())
    .with_call_id("revise-old".into());
    let mut model_input = serde_json::to_value(&input).unwrap();
    model_input["properties"] = Value::Array(
        input
            .properties
            .iter()
            .map(|(name, value)| serde_json::json!({"name":name,"value":value}))
            .collect(),
    );
    let outcome = revise
        .call(
            serde_json::json!({"request":{"command":"revise","expected":old,"input":model_input}})
                .to_string(),
        )
        .await;
    assert_eq!(
        store.head(&old.record).unwrap().pin.revision,
        2,
        "the write must have committed before checking its result"
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    let (call, result) = store
        .tool_history(&active.run.thread_id, "revise-old")
        .unwrap();
    assert!(call.as_ref().unwrap().sources.contains(&old));
    let result = result.unwrap();
    assert!(matches!(
        result.history.as_ref().unwrap().kind,
        HistoryKind::ToolResult {
            outcome: ToolOutcome::Succeeded,
            ..
        }
    ));
    assert!(store.read(&result.pin).is_ok());
    let count = history(&coordinator, &active.run.thread_id).await.len();
    drop(inspect);
    drop(revise);
    drop(registry);
    drop(tool);
    drop(store);
    drop(active);
    drop(coordinator);
    let database = Arc::new(MemoryDatabase::open_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    let recovered = ContextCoordinator::new(database, runtime).unwrap();
    assert_eq!(recovered.recover_interrupted().await.unwrap(), 0);
    assert_eq!(
        recovered
            .runtime
            .get_tool_call("revise-old")
            .await
            .unwrap()
            .unwrap()
            .outcome,
        Some(plugin_tools::types::ToolOutcome::Succeeded)
    );
    assert_eq!(
        history(&recovered, "inspect-then-revise").await.len(),
        count
    );
    let store = recovered
        .database
        .context(recovered.access(None, Actor::User))
        .unwrap();
    let current = store.head(&old.record).unwrap().pin;
    store.purge(OperationId::new(), current).unwrap();
    assert!(matches!(
        store.read(&result.pin),
        Err(ContextError::Unavailable(_))
    ));
}

#[tokio::test]
async fn lagged_subscriber_does_not_lose_stream_or_large_tool_originals() {
    let (_tmp, coordinator) = coordinator();
    let turn = turn(&coordinator, "lagged").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let (events, mut subscriber) = broadcast::channel(1);
    let mut fragments = (0..130)
        .map(|i| MockStreamEvent::text(format!("fragment-{i};")))
        .collect::<Vec<_>>();
    fragments.push(MockStreamEvent::final_response_with_default_usage());
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call("evidence", "echo", serde_json::json!({"part":1})),
            MockStreamEvent::final_response_with_default_usage(),
        ],
        fragments,
    ]);
    run_agent_with_model(
        model,
        params(
            turn.clone(),
            &registry(900_000, calls.clone()),
            events,
            32768,
        ),
    )
    .await
    .unwrap();
    finish(&turn).await;
    assert!(matches!(
        subscriber.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let entries = history(&coordinator, "lagged").await;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                entry.history.as_ref().unwrap().kind,
                HistoryKind::AssistantFragment { .. }
            ))
            .count(),
        130
    );
    let result = entries
        .iter()
        .find(|entry| {
            matches!(
                entry.history.as_ref().unwrap().kind,
                HistoryKind::ToolResult { .. }
            )
        })
        .unwrap();
    assert!(result.payload.bytes > 512 * 1024);
    let mut raw = Vec::new();
    let mut offset = 0;
    loop {
        let page = coordinator
            .read_payload(result.pin.clone(), offset, 4096)
            .await
            .unwrap();
        assert!(page.bytes.len() <= 4096);
        raw.extend(page.bytes);
        match page.next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    let original: AgentEvent = serde_json::from_slice(&raw).unwrap();
    let AgentEvent::ToolEnd { result, .. } = original else {
        panic!("wrong original")
    };
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        result["original"].as_str().unwrap(),
        "完整原文abc".repeat(900_000 / 15)
    );
    let turns = coordinator
        .runtime
        .load_conversation_turns("lagged")
        .await
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, ConversationStatus::Completed);
    let text = turns[0]
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ConversationItemContent::AssistantMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(text.starts_with("fragment-0;"));
    assert!(text.ends_with("fragment-129;"));
    assert!(turns[0].items.iter().all(|item| item.source.is_some()));
}

#[tokio::test]
async fn agent_saved_inference_is_immediately_recalled_across_sessions_and_agents() {
    let (_tmp, coordinator) = coordinator();
    let turn = turn(&coordinator, "source-session").await;
    let invocation = ToolInvocationContext::global(&standard_snapshot())
        .with_run(turn.run.clone())
        .with_invocation_id("save-inference");
    let input = serde_json::json!({"command":"save_note", "text":"Project cobalt requires point-in-time data", "title":"cobalt constraint", "sources":[turn.user.pin]});
    let tool = coordinator.tool();
    let receipt = tool.handler.execute(&input, &invocation).await.unwrap();
    assert_eq!(
        receipt,
        tool.handler.execute(&input, &invocation).await.unwrap()
    );
    let mut next = RunContext::chat("another-session", &worker_snapshot());
    next.parent_run_id = Some(turn.run.run_id.clone());
    let found = coordinator.recall(&next, "cobalt".into()).await.unwrap();
    assert_eq!(found.hits.len(), 1);
    assert_eq!(
        found.hits[0].record.header.information,
        InformationKind::Inference
    );
    assert_eq!(
        found.hits[0].record.header.provenance.agent.as_deref(),
        Some(standard_snapshot().profile_id.as_str())
    );
    assert_eq!(
        found.hits[0].record.header.sources,
        std::slice::from_ref(&turn.user.pin)
    );
    let isolated = coordinator
        .database
        .context(ContextAccess::new("another-user", Actor::Assistant))
        .unwrap();
    assert!(isolated
        .recall(ContextQuery {
            text: "cobalt".into(),
            seeds: vec![],
            valid_at_ms: None,
            budget: RecallBudget::default()
        })
        .unwrap()
        .hits
        .is_empty());
    assert!(tool.handler.execute(&serde_json::json!({"command":"save_note","text":"forged","sources":[turn.user.pin],"actor":"user"}), &invocation).await.is_err());
}

#[tokio::test]
async fn interrupted_dispatch_becomes_unknown_and_recovery_never_reexecutes_it() {
    let (_tmp, coordinator) = coordinator();
    let turn = turn(&coordinator, "interrupted").await;
    turn.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
    turn.emit(AgentEvent::TextDelta {
        delta: "partial".into(),
    })
    .await
    .unwrap();
    turn.emit(AgentEvent::ToolStart {
        tool_name: "write_milestone".into(),
        tool_call_id: "existing-write".into(),
        arguments: serde_json::json!({"id":"m1"}),
        effect_contract: ToolEffectContract::non_idempotent_write(),
        memory_exposure: MemoryExposureContract::none(),
    })
    .await
    .unwrap();
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 2);
    assert_eq!(coordinator.recover_interrupted().await.unwrap(), 0);
    let entries = history(&coordinator, "interrupted").await;
    assert!(entries.iter().any(|header| matches!(
        header.history.as_ref().unwrap().kind,
        HistoryKind::AssistantTerminal {
            status: MessageStatus::Interrupted,
            ..
        }
    )));
    let result = coordinator
        .runtime
        .get_tool_call("existing-write")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        result.outcome,
        Some(plugin_tools::types::ToolOutcome::EffectUnknown)
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                entry.history.as_ref().unwrap().kind,
                HistoryKind::ToolCall { .. }
            ))
            .count(),
        1
    );
}

#[derive(Clone, Default)]
struct WindowModel {
    steps: Arc<AtomicUsize>,
    checkpoints: Arc<AtomicUsize>,
    fail_checkpoint: bool,
    requests: Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
}

impl CompletionModel for WindowModel {
    type Response = MockResponse;
    type StreamingResponse = MockResponse;
    type Client = ();
    fn make(_: &(), _: impl Into<String>) -> Self {
        Self::default()
    }
    async fn completion(
        &self,
        _: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        Err(CompletionError::ProviderError(
            "streaming only fixture".into(),
        ))
    }
    async fn stream(
        &self,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        assert_protocol(request.chat_history.iter());
        let checkpoint = request.tools.is_empty();
        self.requests.lock().unwrap().push(request.clone());
        let events = if checkpoint {
            self.checkpoints.fetch_add(1, Ordering::SeqCst);
            if self.fail_checkpoint {
                vec![MockStreamEvent::text("invalid checkpoint")]
            } else {
                vec![MockStreamEvent::text(serde_json::json!({"goal":"complete the research","constraints":["keep the session"],"progress":[format!("{} steps completed", self.steps.load(Ordering::SeqCst))],"next_step":"continue research"}).to_string())]
            }
        } else {
            let step = self.steps.fetch_add(1, Ordering::SeqCst);
            if step < 10 {
                vec![
                    MockStreamEvent::text(format!("evidence {step}: {}", "x".repeat(1800))),
                    MockStreamEvent::tool_call(
                        format!("call-{step}"),
                        "echo",
                        serde_json::json!({"step":step}),
                    ),
                ]
            } else {
                vec![MockStreamEvent::text("research complete")]
            }
        };
        let mut events = events;
        events.push(MockStreamEvent::final_response_with_total_tokens(100));
        MockCompletionModel::from_stream_turns([events])
            .stream(request)
            .await
    }
}

fn assert_protocol<'a>(messages: impl Iterator<Item = &'a Message>) {
    let mut pending = std::collections::HashSet::new();
    for message in messages {
        match message {
            Message::Assistant { content, .. } => {
                assert!(pending.is_empty(), "unpaired calls before next assistant");
                for content in content.iter() {
                    if let AssistantContent::ToolCall(call) = content {
                        assert!(pending.insert(call.id.clone()));
                    }
                }
            }
            Message::User { content } => {
                for content in content.iter() {
                    if let UserContent::ToolResult(result) = content {
                        assert!(pending.remove(&result.id), "orphan result {}", result.id);
                    }
                }
            }
            _ => {}
        }
    }
    assert!(pending.is_empty(), "unpaired tool calls");
}

#[tokio::test]
async fn three_window_switches_keep_one_run_and_restore_without_duplicate_history() {
    let (_tmp, coordinator) = coordinator();
    let active_turn = turn(&coordinator, "continuous").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let model = WindowModel::default();
    let (events, _) = broadcast::channel(4);
    let registry = registry(6000, calls.clone());
    let mut request = params(active_turn.clone(), &registry, events, 8192);
    request.control = Arc::new(AgentRunControl::new(
        miumiu_contracts::llm::AgentRunBudget {
            max_model_iterations: std::num::NonZeroUsize::new(32),
            ..Default::default()
        },
    ));
    let result = run_agent_with_model(model.clone(), request).await.unwrap();
    assert!(model.checkpoints.load(Ordering::SeqCst) >= 3);
    assert_eq!(calls.load(Ordering::SeqCst), 10);
    assert_eq!(result.stop_reason, StopReason::Stop);
    for (index, request) in model
        .requests
        .lock()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(_, request)| !request.tools.is_empty())
    {
        // Rig moves the preamble into a canonical System message at build time.
        let preamble = serde_json::to_string(&request.chat_history).unwrap();
        assert!(preamble.contains(&format!(
            "Model responses remaining in this run: {}",
            32 - index
        )));
        assert!(preamble.contains("Do not repeat unknown effects"));
    }
    finish(&active_turn).await;
    let originals = history(&coordinator, "continuous").await;
    assert!(originals
        .iter()
        .all(|header| header.provenance.run.as_deref() == Some(&active_turn.run.run_id)));
    assert_eq!(
        originals
            .iter()
            .filter(|header| matches!(
                header.history.as_ref().unwrap().kind,
                HistoryKind::UserMessage
            ))
            .count(),
        1
    );
    assert_eq!(
        originals
            .iter()
            .filter(|header| matches!(
                header.history.as_ref().unwrap().kind,
                HistoryKind::ToolCall { .. }
            ))
            .count(),
        10
    );
    assert_eq!(
        originals
            .iter()
            .filter(|header| matches!(
                header.history.as_ref().unwrap().kind,
                HistoryKind::ToolResult { .. }
            ))
            .count(),
        10
    );
    for (i, header) in originals.iter().enumerate() {
        assert_eq!(header.history.as_ref().unwrap().sequence, i as u64 + 1);
    }
    let checkpoint = coordinator
        .database
        .context(coordinator.access(None, Actor::System))
        .unwrap()
        .latest_checkpoint("continuous")
        .unwrap()
        .unwrap();
    assert!(checkpoint.checkpoint.unwrap().window >= 3);
    let restored = coordinator.restore_window("continuous").await.unwrap();
    assert_protocol(restored.iter());
    assert!(serde_json::to_string(&restored)
        .unwrap()
        .contains("research complete"));
    assert_eq!(originals, history(&coordinator, "continuous").await);
    // New user input extends the same session while remaining a distinct run.
    let next = turn(&coordinator, "continuous").await;
    assert_ne!(next.run.run_id, active_turn.run.run_id);
    assert_eq!(
        history(&coordinator, "continuous").await.len(),
        originals.len() + 1
    );
}

#[tokio::test]
async fn checkpoint_generation_uses_the_same_iteration_and_token_budget_as_task_requests() {
    use miumiu_contracts::llm::AgentRunBudget;
    use std::num::{NonZeroU64, NonZeroUsize};

    for (budget, expected) in [
        (
            AgentRunBudget {
                max_model_iterations: NonZeroUsize::new(1),
                ..Default::default()
            },
            StopReason::IterationLimit,
        ),
        (
            AgentRunBudget {
                max_total_tokens: NonZeroU64::new(1),
                ..Default::default()
            },
            StopReason::TokenBudget,
        ),
    ] {
        let (_tmp, coordinator) = coordinator();
        let active = turn(&coordinator, "checkpoint-budget").await;
        assert!(coordinator
            .request_compaction("checkpoint-budget")
            .await
            .unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = registry(128, calls.clone());
        let model = WindowModel::default();
        let (events, _) = broadcast::channel(32);
        let mut request = params(active.clone(), &registry, events, 8192);
        request.control = Arc::new(AgentRunControl::new(budget));
        let result = run_agent_with_model(model.clone(), request).await.unwrap();

        assert_eq!(result.stop_reason, expected);
        assert_eq!(model.checkpoints.load(Ordering::SeqCst), 1);
        assert_eq!(model.steps.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // One model iteration ran and returned usage before the budget cut off
        // the loop; the checkpoint counter above already proves the single call.
        assert!(result.usage.total_tokens > 0);
        assert!(coordinator
            .database
            .context(coordinator.access(None, Actor::System))
            .unwrap()
            .latest_checkpoint("checkpoint-budget")
            .unwrap()
            .is_some());
        let restored = coordinator
            .restore_window("checkpoint-budget")
            .await
            .unwrap();
        assert_protocol(restored.iter());
        assert!(!restored.is_empty());
    }
}

#[tokio::test]
async fn durable_history_does_not_grant_the_context_tool_to_a_minimal_profile() {
    let (_tmp, coordinator) = coordinator();
    let registry = registry(128, Arc::new(AtomicUsize::new(0)));
    registry.register_shared(coordinator.tool());
    let minimal = miumiu_contracts::features::minimal_profile()
        .snapshot()
        .unwrap();
    let run = RunContext::chat("minimal-history", &minimal);
    let record = ConversationTurnRecord::new(
        "minimal-history",
        &run.run_id,
        RunKind::Chat,
        "retain this original",
    );
    let active = coordinator
        .begin_turn(
            run.clone(),
            vec![ChatContentPart::text("retain this original")],
            record,
            None,
        )
        .await
        .unwrap();
    let snapshot = registry.snapshot(FeatureScopeId::GLOBAL, &minimal);
    assert!(snapshot.get("context").is_none());
    assert!(registry.get("context").is_some());
    let result = snapshot
        .execute(
            "context",
            &serde_json::json!({"request":{"command":"inspect","pin":active.user.pin}}),
            &ToolInvocationContext::global(&minimal).with_run(run),
        )
        .await
        .unwrap();
    assert_eq!(
        result.outcome,
        plugin_tools::types::ToolOutcome::RejectedBeforeDispatch
    );
    assert!(!result.success);
    assert_eq!(history(&coordinator, "minimal-history").await.len(), 1);
    assert!(
        serde_json::to_string(&coordinator.restore_window("minimal-history").await.unwrap())
            .unwrap()
            .contains("retain this original")
    );
}

#[tokio::test]
async fn invalid_checkpoint_retains_originals_and_cannot_replay_tool_effects() {
    let (_tmp, coordinator) = coordinator();
    let turn = turn(&coordinator, "failed-checkpoint").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let model = WindowModel {
        fail_checkpoint: true,
        ..WindowModel::default()
    };
    let (events, _) = broadcast::channel(4);
    let error = run_agent_with_model(
        model.clone(),
        params(turn, &registry(6000, calls.clone()), events, 8192),
    )
    .await
    .err()
    .unwrap();
    assert!(error.is::<NonReplayableAgentError>());
    assert_eq!(model.checkpoints.load(Ordering::SeqCst), 1);
    assert!(calls.load(Ordering::SeqCst) >= 1);
    let originals = history(&coordinator, "failed-checkpoint").await;
    let restored = coordinator
        .restore_window("failed-checkpoint")
        .await
        .unwrap();
    assert_protocol(restored.iter());
    assert!(serde_json::to_string(&restored)
        .unwrap()
        .contains("evidence 0"));
    assert_eq!(originals, history(&coordinator, "failed-checkpoint").await);
}

#[tokio::test]
async fn purged_fragment_invalidates_aggregate_checkpoint_and_display_cache() {
    let (_tmp, coordinator) = coordinator();
    let turn = turn(&coordinator, "purged").await;
    turn.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
    turn.emit(AgentEvent::TextDelta {
        delta: "withdraw-this-secret".into(),
    })
    .await
    .unwrap();
    let fragment = turn.last_source().await.unwrap();
    turn.finish_model(&Message::assistant("withdraw-this-secret"))
        .await
        .unwrap();
    finish(&turn).await;
    let checkpoint = turn
        .save_checkpoint(
            plugin_context::window::CheckpointSummary {
                goal: "test".into(),
                constraints: vec![],
                progress: vec!["withdraw-this-secret".into()],
                next_step: "continue".into(),
            },
            turn.checkpoint_anchor().await.unwrap(),
        )
        .await
        .unwrap();
    let checkpoint_pin: RecordPin =
        serde_json::from_value(checkpoint["header"]["pin"].clone()).unwrap();
    let owner = coordinator
        .database
        .context(ContextAccess::new(OWNER, Actor::User))
        .unwrap();
    owner.purge(OperationId::new(), fragment).unwrap();
    assert!(matches!(
        owner.read(&checkpoint_pin),
        Err(ContextError::Unavailable(_))
    ));
    let restored = coordinator.restore_window("purged").await.unwrap();
    assert!(!serde_json::to_string(&restored)
        .unwrap()
        .contains("withdraw-this-secret"));
    let display = coordinator
        .runtime
        .load_conversation_turns("purged")
        .await
        .unwrap();
    assert!(!serde_json::to_string(&display)
        .unwrap()
        .contains("withdraw-this-secret"));
}

#[tokio::test]
async fn committed_terminal_with_lost_ack_does_not_poison_later_history() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "terminal-ack").await;
    active
        .emit(AgentEvent::TurnStart { turn: 0 })
        .await
        .unwrap();
    active
        .emit(AgentEvent::TextDelta {
            delta: "committed answer".into(),
        })
        .await
        .unwrap();
    coordinator.test_set_fail_ack(true);
    assert!(active
        .finish_model(&Message::assistant("committed answer"))
        .await
        .is_err());
    active
        .emit(AgentEvent::Error {
            message: "transport acknowledgement lost".into(),
        })
        .await
        .unwrap();
    let _next = turn(&coordinator, "terminal-ack").await;
    let records = history(&coordinator, "terminal-ack").await;
    let terminals = records
        .iter()
        .filter(|record| {
            matches!(
                record.history.as_ref().unwrap().kind,
                HistoryKind::AssistantTerminal { .. }
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1);
    assert!(matches!(
        terminals[0].history.as_ref().unwrap().kind,
        HistoryKind::AssistantTerminal {
            status: MessageStatus::Completed,
            ..
        }
    ));
    assert!(coordinator
        .state
        .scan_prefix(NS_PENDING, [], 10)
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn purged_call_cannot_return_through_aggregate_cache_or_loaded_window() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "tool-purge").await;
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::text("private-call-copy"),
            MockStreamEvent::tool_call(
                "private",
                "echo",
                serde_json::json!({"secret":"private-call-copy"}),
            ),
            MockStreamEvent::final_response_with_default_usage(),
        ],
        vec![
            MockStreamEvent::text("done"),
            MockStreamEvent::final_response_with_default_usage(),
        ],
    ]);
    let (events, _) = broadcast::channel(8);
    run_agent_with_model(
        model,
        params(
            active.clone(),
            &registry(16, Arc::new(AtomicUsize::new(0))),
            events,
            8192,
        ),
    )
    .await
    .unwrap();
    finish(&active).await;
    let mut loaded = coordinator.restore_window("tool-purge").await.unwrap();
    assert!(serde_json::to_string(&loaded)
        .unwrap()
        .contains("private-call-copy"));
    let records = history(&coordinator, "tool-purge").await;
    let call = records
        .iter()
        .find(|record| {
            matches!(
                record.history.as_ref().unwrap().kind,
                HistoryKind::ToolCall { .. }
            )
        })
        .unwrap();
    coordinator
        .database
        .context(ContextAccess::new(OWNER, Actor::User))
        .unwrap()
        .purge(OperationId::new(), call.pin.clone())
        .unwrap();
    assert!(
        !serde_json::to_string(&coordinator.restore_window("tool-purge").await.unwrap())
            .unwrap()
            .contains("private-call-copy")
    );
    for value in [
        serde_json::to_value(coordinator.runtime.list_chat_sessions(10).await.unwrap()).unwrap(),
        serde_json::to_value(
            coordinator
                .runtime
                .get_conversation_turn("tool-purge", &active.run.run_id)
                .await
                .unwrap(),
        )
        .unwrap(),
        serde_json::to_value(
            coordinator
                .runtime
                .load_chat_messages("tool-purge")
                .await
                .unwrap(),
        )
        .unwrap(),
    ] {
        assert!(!value.to_string().contains("private-call-copy"));
    }
    coordinator.request_compaction("tool-purge").await.unwrap();
    let checkpoint_model = WindowModel::default();
    active
        .prepare_window_with_control(
            &checkpoint_model,
            &mut loaded,
            None,
            &[],
            &WindowBudget::resolve(8192, None, 2048, None).unwrap(),
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            &AgentRunControl::new(Default::default()),
        )
        .await
        .unwrap();
    assert_eq!(checkpoint_model.checkpoints.load(Ordering::SeqCst), 1);
    assert!(
        !format!("{:?}", checkpoint_model.requests.lock().unwrap()).contains("private-call-copy")
    );
}

#[tokio::test]
async fn long_query_and_large_frozen_image_remain_readable_after_file_deletion() {
    use miumiu_contracts::llm::ImageSource;
    let (tmp, coordinator) = coordinator();
    let path = tmp.path().join("original.png");
    let bytes = vec![23_u8; 600 * 1024];
    std::fs::write(&path, &bytes).unwrap();
    let parts = vec![
        ChatContentPart::text("explain this image"),
        ChatContentPart::Image {
            source: ImageSource::LocalPath {
                path: path.to_string_lossy().into_owned(),
            },
            alt: None,
        },
    ];
    let run = RunContext::chat("large-image", &standard_snapshot());
    let record = ConversationTurnRecord::new(
        "large-image",
        &run.run_id,
        RunKind::Chat,
        "explain this image",
    );
    let active = coordinator
        .begin_turn(run, parts.clone(), record, None)
        .await
        .unwrap();
    std::fs::remove_file(path).unwrap();
    let model_parts = coordinator
        .frozen_model_parts(&parts, &active.user_parts, parts.clone())
        .await
        .unwrap();
    assert!(matches!(
        &model_parts[1],
        ChatContentPart::Image {
            source: ImageSource::Base64 { .. },
            ..
        }
    ));
    let prefix = coordinator
        .recall_prefix(&active.run, "文档代码".repeat(4097), None)
        .await
        .unwrap();
    assert!(prefix.contains("recalled"));
    active
        .emit(AgentEvent::TurnStart { turn: 0 })
        .await
        .unwrap();
    active
        .emit(AgentEvent::TextDelta {
            delta: "visible response".into(),
        })
        .await
        .unwrap();
    active
        .finish_model(&Message::assistant("visible response"))
        .await
        .unwrap();
    finish(&active).await;
    let display = coordinator.conversation("large-image").await.unwrap();
    assert_eq!(display.len(), 1);
    assert!(serde_json::to_string(&display)
        .unwrap()
        .contains("visible response"));
    let mut raw = Vec::new();
    let mut offset = 0;
    loop {
        let source = coordinator
            .read_source("large-image", 1, offset, 8192)
            .await
            .unwrap();
        raw.extend(source.page.bytes);
        match source.page.next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    let original: UserHistory = serde_json::from_slice(&raw).unwrap();
    let ChatContentPart::Image {
        source: ImageSource::Base64 { data, .. },
        ..
    } = &original.parts[1]
    else {
        panic!("image was not frozen");
    };
    use base64::Engine;
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap(),
        bytes
    );
}

#[tokio::test]
async fn checkpoint_invalidation_can_recover_a_history_larger_than_the_model() {
    let (_tmp, coordinator) = coordinator();
    let mut original_source = None;
    for _ in 0..4 {
        let active = turn(&coordinator, "long-recovery").await;
        original_source = Some(active.user.pin.clone());
        active
            .emit(AgentEvent::TurnStart { turn: 0 })
            .await
            .unwrap();
        active
            .emit(AgentEvent::TextDelta {
                delta: "evidence ".repeat(1800),
            })
            .await
            .unwrap();
        active
            .finish_model(&Message::assistant("evidence ".repeat(1800)))
            .await
            .unwrap();
        finish(&active).await;
        active
            .save_checkpoint(
                plugin_context::window::CheckpointSummary {
                    goal: "research".into(),
                    constraints: vec![],
                    progress: vec!["old progress".into()],
                    next_step: "continue".into(),
                },
                active.checkpoint_anchor().await.unwrap(),
            )
            .await
            .unwrap();
    }
    let owner = coordinator
        .database
        .context(coordinator.access(None, Actor::System))
        .unwrap();
    let kind = owner
        .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
        .unwrap()
        .pin;
    let input = ObjectInput {
        type_pin: kind,
        scope: Scope::Personal,
        properties: std::collections::BTreeMap::from([(
            "text".into(),
            serde_json::json!("research correction"),
        )]),
        sources: vec![original_source.unwrap()],
        information: InformationKind::Observation,
        temporal: mmdb::native_memory::TemporalFacts::observed_at(1),
    };
    let saved = owner
        .save_object(OperationId::new(), input.clone())
        .unwrap();
    owner
        .revise_object(OperationId::new(), saved.pin, input)
        .unwrap();
    let restored = coordinator.restore_window("long-recovery").await.unwrap();
    assert!(serde_json::to_vec(&restored).unwrap().len() > 30_000);
    let active = turn(&coordinator, "long-recovery").await;
    let (events, _) = broadcast::channel(8);
    let model = WindowModel::default();
    model.steps.store(10, Ordering::SeqCst);
    let tools = registry(16, Arc::new(AtomicUsize::new(0)));
    let mut request = params(active.clone(), &tools, events, 8192);
    request.history = restored;
    run_agent_with_model(model.clone(), request).await.unwrap();
    assert!(model.checkpoints.load(Ordering::SeqCst) >= 1);
    let checkpoint = owner.latest_checkpoint("long-recovery").unwrap().unwrap();
    assert!(owner.read(&checkpoint.pin).is_ok());
    assert_protocol(
        coordinator
            .restore_window("long-recovery")
            .await
            .unwrap()
            .iter(),
    );
}

#[tokio::test]
async fn live_quality_checkpoint_reanchors_a_historically_readable_stale_source() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "revision-checkpoint").await;
    let owner = coordinator
        .database
        .context(coordinator.access(None, Actor::System))
        .unwrap();
    let kind = owner
        .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
        .unwrap()
        .pin;
    let input = ObjectInput {
        type_pin: kind.clone(),
        scope: Scope::Personal,
        properties: std::collections::BTreeMap::from([(
            "text".into(),
            serde_json::json!("original conclusion"),
        )]),
        sources: vec![active.user.pin.clone()],
        information: InformationKind::Inference,
        temporal: mmdb::native_memory::TemporalFacts::observed_at(1),
    };
    let original = owner
        .save_object(OperationId::new(), input.clone())
        .unwrap()
        .pin;
    let summary = || plugin_context::window::CheckpointSummary {
        goal: "continue study".into(),
        constraints: vec![],
        progress: vec!["source reviewed".into()],
        next_step: "write report".into(),
    };
    active
        .save_checkpoint(summary(), active.checkpoint_anchor().await.unwrap())
        .await
        .unwrap();
    let first = owner
        .latest_checkpoint("revision-checkpoint")
        .unwrap()
        .unwrap()
        .pin;
    let derived = owner
        .save_object(
            OperationId::new(),
            ObjectInput {
                sources: vec![first.clone()],
                ..input.clone()
            },
        )
        .unwrap()
        .pin;
    active.add_context_sources(vec![derived]).await.unwrap();
    active
        .emit(AgentEvent::TurnStart { turn: 0 })
        .await
        .unwrap();
    active
        .emit(AgentEvent::TextDelta {
            delta: "checkpoint-derived evidence".into(),
        })
        .await
        .unwrap();
    active
        .finish_model(&Message::assistant("checkpoint-derived evidence"))
        .await
        .unwrap();
    let old_anchor = active.last_source().await.unwrap();
    owner
        .revise_object(OperationId::new(), original, input)
        .unwrap();
    assert!(owner.read(&old_anchor).is_ok());
    assert!(owner
        .validate_current(std::slice::from_ref(&old_anchor), None)
        .is_err());
    let anchor = active.checkpoint_anchor().await.unwrap();
    active
        .save_checkpoint(summary(), anchor)
        .await
        .expect("a stale historical anchor must be replaced before saving current recovery state");
    let current = owner
        .latest_checkpoint("revision-checkpoint")
        .unwrap()
        .unwrap();
    assert_ne!(current.pin, first);
    owner
        .validate_current(std::slice::from_ref(&current.pin), None)
        .unwrap();
    assert!(
        owner.read(&old_anchor).is_ok(),
        "reanchoring does not erase history"
    );
}

#[tokio::test]
async fn clear_and_undo_change_views_without_deleting_originals() {
    let (_tmp, coordinator) = coordinator();
    let first = turn(&coordinator, "views").await;
    first.emit(AgentEvent::TurnStart { turn: 0 }).await.unwrap();
    first
        .emit(AgentEvent::TextDelta {
            delta: "reversible first result".into(),
        })
        .await
        .unwrap();
    first
        .finish_model(&Message::assistant("reversible first result"))
        .await
        .unwrap();
    finish(&first).await;
    coordinator
        .runtime
        .set_conversation_disposition(
            "views",
            &first.run.run_id,
            miumiu_storage_contracts::conversation::ConversationDisposition::Undone,
        )
        .await
        .unwrap();
    assert!(
        !serde_json::to_string(&coordinator.restore_window("views").await.unwrap())
            .unwrap()
            .contains("reversible first result")
    );
    assert_eq!(
        coordinator.conversation("views").await.unwrap()[0].disposition,
        miumiu_storage_contracts::conversation::ConversationDisposition::Undone
    );
    coordinator
        .runtime
        .clear_conversation_turns("views")
        .await
        .unwrap();
    assert!(coordinator.conversation("views").await.unwrap().is_empty());
    assert!(coordinator
        .restore_window("views")
        .await
        .unwrap()
        .is_empty());
    assert!(!coordinator
        .read_payload(first.user.pin.clone(), 0, 8192)
        .await
        .unwrap()
        .bytes
        .is_empty());
    let _next = turn(&coordinator, "views").await;
    assert_eq!(coordinator.conversation("views").await.unwrap().len(), 1);
}

#[tokio::test]
async fn non_json_originals_remain_readable_without_changing_runtime_views() {
    let (_tmp, coordinator) = coordinator();
    let _active = turn(&coordinator, "raw-originals").await;
    let expected =
        serde_json::to_value(coordinator.restore_window("raw-originals").await.unwrap()).unwrap();
    let store = coordinator
        .database
        .context(coordinator.access(None, Actor::System))
        .unwrap();
    for (index, original) in ["完整原文😀", r#"{"session_clear":true}"#]
        .iter()
        .enumerate()
    {
        let record = store
            .append_history(
                OperationId::new(),
                HistoryInput {
                    sources: Vec::new(),
                    session: "raw-originals".into(),
                    event_id: format!("raw-{index}"),
                    scope: Scope::Personal,
                    kind: HistoryKind::Notice,
                    media_type: "text/plain".into(),
                    occurred_at_ms: 1,
                    expected_sequence: None,
                },
                original.as_bytes(),
            )
            .unwrap();
        assert_eq!(
            coordinator
                .conversation("raw-originals")
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            serde_json::to_value(coordinator.restore_window("raw-originals").await.unwrap())
                .unwrap(),
            expected
        );
        assert_eq!(
            coordinator
                .read_payload(record.pin, 0, 8192)
                .await
                .unwrap()
                .bytes,
            original.as_bytes()
        );
    }
    store
        .append_history(
            OperationId::new(),
            HistoryInput {
                sources: Vec::new(),
                session: "raw-originals".into(),
                event_id: "invalid-json-event".into(),
                scope: Scope::Personal,
                kind: HistoryKind::Notice,
                media_type: "application/json".into(),
                occurred_at_ms: 1,
                expected_sequence: None,
            },
            &b"invalid JSON"[..],
        )
        .unwrap();
    assert!(coordinator.conversation("raw-originals").await.is_err());
}

#[tokio::test]
async fn presentation_previews_reference_the_readable_original_after_later_source_purge() {
    let (_tmp, coordinator) = coordinator();
    let mut record = ConversationTurnRecord::new(
        "presentation-source",
        "presentation-run",
        RunKind::Workflow,
        "earlier original",
    );
    record.status = ConversationStatus::Completed;
    coordinator
        .runtime
        .upsert_conversation_turn(&record)
        .await
        .unwrap();
    let first = history(&coordinator, "presentation-source")
        .await
        .pop()
        .unwrap()
        .pin;
    record.items[0].content = ConversationItemContent::UserMessage {
        text: "later unavailable original".into(),
    };
    coordinator
        .runtime
        .upsert_conversation_turn(&record)
        .await
        .unwrap();
    let later = history(&coordinator, "presentation-source")
        .await
        .pop()
        .unwrap()
        .pin;
    let owner = coordinator
        .database
        .context(ContextAccess::new(OWNER, Actor::User))
        .unwrap();
    owner.purge(OperationId::new(), later.clone()).unwrap();
    let view = coordinator
        .conversation("presentation-source")
        .await
        .unwrap();
    assert_eq!(view.len(), 1);
    assert_eq!(view[0].items[0].source.as_ref(), Some(&first));
    assert!(
        matches!(&view[0].items[0].content, ConversationItemContent::UserMessage { text } if text == "earlier original")
    );
    assert!(coordinator.read_payload(later, 0, 8192).await.is_err());
    let bytes = coordinator
        .read_payload(first, 0, 8192)
        .await
        .unwrap()
        .bytes;
    assert!(String::from_utf8(bytes)
        .unwrap()
        .contains("earlier original"));
}

#[tokio::test]
async fn committed_session_undo_excludes_native_turn_after_restart_and_keeps_originals() {
    use miumiu_contracts::llm::ChatMessage;
    let (tmp, coordinator) = coordinator();
    let mut turns = Vec::new();
    for (input, answer) in [
        ("keep this question", "keep this answer"),
        ("undo this question", "undo this answer"),
    ] {
        let run = RunContext::chat("committed-undo", &standard_snapshot());
        let record =
            ConversationTurnRecord::new("committed-undo", &run.run_id, RunKind::Chat, input);
        let active = coordinator
            .begin_turn(run, vec![ChatContentPart::text(input)], record, None)
            .await
            .unwrap();
        active
            .emit(AgentEvent::TurnStart { turn: 0 })
            .await
            .unwrap();
        active
            .emit(AgentEvent::TextDelta {
                delta: answer.into(),
            })
            .await
            .unwrap();
        active
            .finish_model(&Message::assistant(answer))
            .await
            .unwrap();
        finish(&active).await;
        turns.push(active);
    }
    let kept = vec![
        ChatMessage::User("keep this question".into()),
        ChatMessage::Assistant("keep this answer".into()),
    ];
    let mut all = kept.clone();
    all.extend([
        ChatMessage::User("undo this question".into()),
        ChatMessage::Assistant("undo this answer".into()),
    ]);
    coordinator
        .runtime
        .persist_session_messages("committed-undo", &turns[1].run.run_id, &all)
        .await
        .unwrap();
    let run_id = turns[1].run.run_id.clone();
    let source = turns[1].user.pin.clone();
    let original = coordinator
        .read_payload(source.clone(), 0, 8192)
        .await
        .unwrap()
        .bytes;
    assert!(
        serde_json::to_string(&coordinator.restore_window("committed-undo").await.unwrap())
            .unwrap()
            .contains("undo this answer")
    );
    assert!(coordinator
        .runtime
        .commit_session_undo(
            "committed-undo",
            &run_id,
            Some((&turns[0].run.run_id, &kept))
        )
        .await
        .unwrap());
    assert!(!coordinator
        .runtime
        .commit_session_undo("committed-undo", &run_id, None)
        .await
        .unwrap());
    let restored =
        serde_json::to_string(&coordinator.restore_window("committed-undo").await.unwrap())
            .unwrap();
    assert!(restored.contains("keep this answer"));
    assert!(
        !restored.contains("undo this question") && !restored.contains("undo this answer"),
        "{restored}"
    );
    drop(turns);
    drop(coordinator);
    let database = Arc::new(MemoryDatabase::open_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    let recovered = ContextCoordinator::new(database, runtime).unwrap();
    let restored =
        serde_json::to_string(&recovered.restore_window("committed-undo").await.unwrap()).unwrap();
    assert!(restored.contains("keep this answer"));
    assert!(
        !restored.contains("undo this question") && !restored.contains("undo this answer"),
        "{restored}"
    );
    assert_eq!(
        recovered.read_payload(source, 0, 8192).await.unwrap().bytes,
        original
    );
    recovered
        .runtime
        .set_conversation_disposition(
            "committed-undo",
            &run_id,
            miumiu_storage_contracts::conversation::ConversationDisposition::Visible,
        )
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&recovered.restore_window("committed-undo").await.unwrap())
            .unwrap()
            .contains("undo this answer")
    );
}

#[tokio::test]
async fn restart_replays_lost_history_ack_from_disk_once() {
    let (tmp, coordinator) = coordinator();
    let run = RunContext::chat("reopen", &standard_snapshot());
    coordinator.test_set_fail_ack(true);
    assert!(coordinator
        .begin_turn(
            run.clone(),
            vec![ChatContentPart::text("durable original")],
            ConversationTurnRecord::new("reopen", &run.run_id, RunKind::Chat, "durable original"),
            None
        )
        .await
        .is_err());
    drop(coordinator);
    let database = Arc::new(MemoryDatabase::open_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    let recovered = ContextCoordinator::new(database, runtime).unwrap();
    assert_eq!(recovered.recover_pending().await.unwrap(), 1);
    assert_eq!(recovered.recover_pending().await.unwrap(), 0);
    assert_eq!(history(&recovered, "reopen").await.len(), 1);
}

#[tokio::test]
async fn live_quality_reference_properties_keep_exact_versions_through_the_model_tool() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "reference-properties").await;
    let store = coordinator
        .database
        .context(coordinator.access(Some(&active.run), Actor::System))
        .unwrap();
    let kind = store
        .define_type(
            OperationId::new(),
            TypeDefinition {
                name: "research.reference_bundle".into(),
                scope: Scope::Personal,
                kind: TypeKind::Object,
                properties: std::collections::BTreeMap::from([
                    (
                        "evidence".into(),
                        PropertyDefinition {
                            value_type: PropertyType::Reference { target_type: None },
                            required: true,
                        },
                    ),
                    (
                        "related".into(),
                        PropertyDefinition {
                            value_type: PropertyType::List {
                                element: Box::new(PropertyType::Reference { target_type: None }),
                            },
                            required: true,
                        },
                    ),
                ]),
            },
        )
        .unwrap()
        .pin;
    let source = active.user.pin.clone();
    let input = serde_json::json!({"request":{"command":"save","input":{
        "type_pin":kind,"scope":"Personal","properties":[
            {"name":"evidence","value":source},{"name":"related","value":[source]}
        ],"sources":[source],"information":"inference",
        "temporal":{"observed_at_ms":1,"source_at_ms":null,"valid_from_ms":null,"valid_to_ms":null}
    }}});
    let tool = coordinator.tool();
    let strict = rig_core::providers::openai::responses_api::ResponsesToolDefinition::function(
        "context",
        "",
        tool.input_schema,
    );
    let validator = jsonschema::validator_for(&strict.parameters).unwrap();
    assert!(
        validator.is_valid(&input),
        "reference values need exact RecordPins"
    );
    let mut unversioned = input.clone();
    unversioned["request"]["input"]["properties"][0]["value"] = serde_json::json!(source.record);
    assert!(!validator.is_valid(&unversioned));
    let invocation = ToolInvocationContext::global(&standard_snapshot())
        .with_run(active.run.clone())
        .with_invocation_id("save-reference-bundle");
    let receipt: WriteReceipt =
        serde_json::from_value(tool.handler.execute(&input, &invocation).await.unwrap()).unwrap();
    let record = store.read(&receipt.pin).unwrap();
    let RecordBody::Object(properties) = record.body else {
        panic!("expected saved object");
    };
    assert_eq!(properties["evidence"], serde_json::json!(source));
    assert_eq!(properties["related"], serde_json::json!([source]));
    assert!(record.header.sources.contains(&source));
    let mut missing_revision = input;
    missing_revision["request"]["input"]["properties"][0]["value"]["revision"] =
        serde_json::json!(999);
    assert!(validator.is_valid(&missing_revision));
    let rejected = ToolInvocationContext::global(&standard_snapshot())
        .with_run(active.run.clone())
        .with_invocation_id("reject-missing-version");
    assert!(tool
        .handler
        .execute(&missing_revision, &rejected)
        .await
        .is_err());
}

#[tokio::test]
async fn business_action_needs_a_binding_and_replays_only_the_durable_result() {
    let (_tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "business-action").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = registry(128, calls.clone());
    let mut echo = registry.get("echo").unwrap();
    echo.effect = ToolEffectContract::non_idempotent_write();
    registry.register_shared(echo);
    let store = coordinator
        .database
        .context(coordinator.access(Some(&active.run), Actor::System))
        .unwrap();
    let kind = store
        .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
        .unwrap()
        .pin;
    let target = store
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: kind.clone(),
                scope: Scope::Personal,
                properties: std::collections::BTreeMap::from([(
                    "text".into(),
                    serde_json::json!("pending"),
                )]),
                sources: vec![active.user.pin.clone()],
                information: InformationKind::Observation,
                temporal: mmdb::native_memory::TemporalFacts::observed_at(1),
            },
        )
        .unwrap()
        .pin;
    let action = store
        .define_action(
            OperationId::new(),
            ActionDefinition {
                name: "pmo.advance".into(),
                description: "Advance the target milestone".into(),
                scope: Scope::Personal,
                target_type: kind.clone(),
                inputs: std::collections::BTreeMap::from([
                    (
                        "text".into(),
                        PropertyDefinition {
                            value_type: PropertyType::Text,
                            required: true,
                        },
                    ),
                    (
                        "evidence".into(),
                        PropertyDefinition {
                            value_type: PropertyType::Reference {
                                target_type: Some(kind.record.clone()),
                            },
                            required: true,
                        },
                    ),
                    (
                        "evidence_list".into(),
                        PropertyDefinition {
                            value_type: PropertyType::List {
                                element: Box::new(PropertyType::Reference {
                                    target_type: Some(kind.record),
                                }),
                            },
                            required: true,
                        },
                    ),
                    (
                        "comment".into(),
                        PropertyDefinition {
                            value_type: PropertyType::Text,
                            required: false,
                        },
                    ),
                ]),
                preconditions: vec![ActionCondition::Equals {
                    property: "text".into(),
                    value: serde_json::json!("pending"),
                }],
                sources: vec![active.user.pin.clone()],
            },
        )
        .unwrap()
        .pin;
    let expected_name = format!("action_{}", action.record.id);
    assert!(registry.get(&expected_name).is_none());
    assert_eq!(
        store.actions_for(&target, 10, None).unwrap().actions.len(),
        1
    );
    let name = coordinator
        .bind_action(
            &registry,
            FeatureScopeId::GLOBAL,
            &standard_snapshot(),
            ActionBinding {
                action: action.clone(),
                tool_name: "echo".into(),
                arguments: std::collections::BTreeMap::from([(
                    "text".into(),
                    ActionArgument::Input {
                        name: "text".into(),
                    },
                )]),
            },
        )
        .await
        .unwrap();
    assert_eq!(name, expected_name);
    // An identically named/typed tool from another feature instance cannot
    // inherit this durable action binding after restoration.
    let other_registry = Arc::new(ToolRegistry::new());
    let mut other_profile = miumiu_contracts::features::standard_profile();
    let other_instance =
        miumiu_contracts::features::FeatureInstanceId::new("other-workspace").unwrap();
    other_profile
        .features
        .iter_mut()
        .find(|instance| instance.feature.as_str() == WORKSPACE_READ)
        .unwrap()
        .id = other_instance.clone();
    let other_features = other_profile.snapshot().unwrap();
    let _other_registration = other_registry
        .register_scoped_for_instance(
            FeatureScopeId::GLOBAL,
            other_instance,
            registry.get("echo").unwrap(),
        )
        .unwrap();
    assert_eq!(
        coordinator
            .restore_action_bindings(&other_registry, FeatureScopeId::GLOBAL, &other_features,)
            .await
            .unwrap(),
        0
    );
    assert!(other_registry
        .snapshot(FeatureScopeId::GLOBAL, &other_features)
        .get(&name)
        .is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let invocation = ToolInvocationContext::global(&standard_snapshot())
        .with_run(active.run.clone())
        .with_invocation_id("advance-1");
    let input = serde_json::json!({"target":target,"inputs":{"text":"completed","evidence":target,"evidence_list":[target],"comment":null}});
    let action_tool = registry.get(&name).unwrap();
    let strict = rig_core::providers::openai::responses_api::ResponsesToolDefinition::function(
        &name,
        &action_tool.description,
        action_tool.input_schema,
    );
    assert!(
        jsonschema::validator_for(&strict.parameters)
            .unwrap()
            .is_valid(&input),
        "strict providers must be able to supply a full target pin"
    );
    let result = registry.execute(&name, &input, &invocation).await.unwrap();
    assert!(result.success, "{:?}", result.error);
    assert!(
        registry
            .execute(&name, &input, &invocation)
            .await
            .unwrap()
            .success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let pin: RecordPin = serde_json::from_value(result.output["pin"].clone()).unwrap();
    let record = store.read(&pin).unwrap();
    assert!(matches!(
        record.body,
        RecordBody::ActionExecution(ActionExecution {
            status: ActionStatus::Succeeded,
            ..
        })
    ));
    let unfinished = ToolInvocationContext::global(&standard_snapshot())
        .with_run(active.run.clone())
        .with_invocation_id("advance-unknown");
    let identity = format!("{}:action:advance-unknown:prepare", active.run.run_id);
    store
        .prepare_action(
            operation_id(&identity),
            ActionInvocation {
                action: action.clone(),
                target: target.clone(),
                inputs: std::collections::BTreeMap::from([
                    ("text".into(), serde_json::json!("completed")),
                    ("evidence".into(), serde_json::json!(target)),
                    ("evidence_list".into(), serde_json::json!([target])),
                ]),
                sources: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        !registry
            .execute(&name, &input, &unfinished)
            .await
            .unwrap()
            .success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let mut changed = registry.get("echo").unwrap();
    changed.feature = FeatureId::new("restricted/test").unwrap();
    registry.register_shared(changed);
    let next = ToolInvocationContext::global(&standard_snapshot())
        .with_run(active.run.clone())
        .with_invocation_id("advance-2");
    assert!(
        !registry
            .execute(&name, &input, &next)
            .await
            .unwrap()
            .success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(coordinator
        .bind_action(
            &registry,
            FeatureScopeId::GLOBAL,
            &standard_snapshot(),
            ActionBinding {
                action: action.clone(),
                tool_name: name.clone(),
                arguments: std::collections::BTreeMap::new()
            }
        )
        .await
        .is_err());
    coordinator
        .database
        .context(coordinator.access(None, Actor::User))
        .unwrap()
        .purge(OperationId::new(), action)
        .unwrap();
    let (tools, _) = coordinator
        .model_tools(&registry, FeatureScopeId::GLOBAL, &standard_snapshot())
        .await
        .unwrap();
    assert!(tools.list_tools().iter().all(
        |tool| tool.name != name && !tool.description.contains("Advance the target milestone")
    ));
    assert!(registry.get(&name).is_none());
}

#[tokio::test]
async fn durable_business_action_result_finishes_after_restart_without_dispatch() {
    let (tmp, coordinator) = coordinator();
    let active = turn(&coordinator, "action-completion-restart").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let registry = registry(128, calls.clone());
    let mut echo = registry.get("echo").unwrap();
    echo.effect = ToolEffectContract::non_idempotent_write();
    registry.register_shared(echo);
    let store = coordinator
        .database
        .context(coordinator.access(Some(&active.run), Actor::System))
        .unwrap();
    let kind = store
        .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
        .unwrap()
        .pin;
    let target = store
        .save_object(
            OperationId::new(),
            ObjectInput {
                type_pin: kind.clone(),
                scope: Scope::Personal,
                properties: std::collections::BTreeMap::from([(
                    "text".into(),
                    serde_json::json!("pending"),
                )]),
                sources: vec![active.user.pin.clone()],
                information: InformationKind::Observation,
                temporal: mmdb::native_memory::TemporalFacts::observed_at(1),
            },
        )
        .unwrap()
        .pin;
    let action = store
        .define_action(
            OperationId::new(),
            ActionDefinition {
                name: "pmo.persisted".into(),
                description: "Persist milestone".into(),
                scope: Scope::Personal,
                target_type: kind,
                inputs: std::collections::BTreeMap::new(),
                preconditions: Vec::new(),
                sources: vec![active.user.pin.clone()],
            },
        )
        .unwrap()
        .pin;
    let name = coordinator
        .bind_action(
            &registry,
            FeatureScopeId::GLOBAL,
            &standard_snapshot(),
            ActionBinding {
                action,
                tool_name: "echo".into(),
                arguments: std::collections::BTreeMap::new(),
            },
        )
        .await
        .unwrap();
    let invocation = ToolInvocationContext::global(&standard_snapshot())
        .with_run(active.run.clone())
        .with_invocation_id("write-once");
    let input = serde_json::json!({"target":target,"inputs":{}});
    coordinator.test_set_fail_action_completion(true);
    assert!(
        !registry
            .execute(&name, &input, &invocation)
            .await
            .unwrap()
            .success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        coordinator
            .state
            .scan_prefix("context.action_completions", [], 10)
            .unwrap()
            .len(),
        1
    );
    let originals = history(&coordinator, "action-completion-restart").await;
    assert!(originals.iter().any(|header| matches!(
        header.history.as_ref().unwrap().kind,
        HistoryKind::ToolResult {
            outcome: ToolOutcome::Succeeded,
            ..
        }
    )));
    drop(store);
    drop(active);
    drop(registry);
    drop(coordinator);
    let database = Arc::new(MemoryDatabase::open_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    let recovered = ContextCoordinator::new(database, runtime).unwrap();
    assert_eq!(recovered.recover_interrupted().await.unwrap(), 1);
    assert_eq!(recovered.recover_interrupted().await.unwrap(), 0);
    assert!(recovered
        .state
        .scan_prefix("context.action_completions", [], 10)
        .unwrap()
        .is_empty());
    let restored_registry = self::registry(128, calls.clone());
    let mut echo = restored_registry.get("echo").unwrap();
    echo.effect = ToolEffectContract::non_idempotent_write();
    restored_registry.register_shared(echo);
    assert_eq!(
        recovered
            .restore_action_bindings(
                &restored_registry,
                FeatureScopeId::GLOBAL,
                &standard_snapshot()
            )
            .await
            .unwrap(),
        1
    );
    let replay = restored_registry
        .execute(&name, &input, &invocation)
        .await
        .unwrap();
    assert!(replay.success, "{:?}", replay.error);
    let pin: RecordPin = serde_json::from_value(replay.output["pin"].clone()).unwrap();
    assert_eq!(replay.context_sources, vec![pin.clone()]);
    let store = recovered
        .database
        .context(recovered.access(None, Actor::System))
        .unwrap();
    assert!(matches!(
        store.read(&pin).unwrap().body,
        RecordBody::ActionExecution(ActionExecution {
            status: ActionStatus::Succeeded,
            ..
        })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        history(&recovered, "action-completion-restart").await,
        originals
    );
}

// ── Item 3: recall digests must be bound to run_id, never globally drained ──

#[tokio::test]
async fn recall_digests_are_bound_per_run_not_global_drain() {
    use tokio::sync::Barrier;

    let (_tmp, coordinator) = coordinator();
    // Attach an in-memory WC store so each recall entry carries a real context
    // version + watermark at recall time.
    coordinator.attach_working_context(Arc::new(plugin_context::WorkingContextStore::new()));

    // Run A saves an alpha-flavoured note; run B saves a beta-flavoured note.
    let turn_a = turn(&coordinator, "recall-iso-a").await;
    let invocation_a = ToolInvocationContext::global(&standard_snapshot())
        .with_run(turn_a.run.clone())
        .with_invocation_id("save-a");
    coordinator
        .tool()
        .handler
        .execute(
            &serde_json::json!({"command":"save_note","text":"alpha memo about xylophone tuning","title":"alpha note","sources":[turn_a.user.pin]}),
            &invocation_a,
        )
        .await
        .unwrap();

    let turn_b = turn(&coordinator, "recall-iso-b").await;
    let invocation_b = ToolInvocationContext::global(&standard_snapshot())
        .with_run(turn_b.run.clone())
        .with_invocation_id("save-b");
    coordinator
        .tool()
        .handler
        .execute(
            &serde_json::json!({"command":"save_note","text":"beta memo about zebra grazing","title":"beta note","sources":[turn_b.user.pin]}),
            &invocation_b,
        )
        .await
        .unwrap();

    let run_a = turn_a.run.clone();
    let run_b = turn_b.run.clone();
    let a_id = run_a.run_id.clone();
    let b_id = run_b.run_id.clone();
    let run_a_later = run_a.clone();

    // Barrier forces the two recalls to interleave instead of serialising.
    let barrier = Arc::new(Barrier::new(2));
    let ca = coordinator.clone();
    let cb = coordinator.clone();
    let (ba, bb) = (barrier.clone(), barrier);
    tokio::join!(
        async move {
            ba.wait().await;
            ca.recall_prefix_with_sources(&run_a, "alpha query".into(), None)
                .await
                .unwrap();
        },
        async move {
            bb.wait().await;
            cb.recall_prefix_with_sources(&run_b, "beta query".into(), None)
                .await
                .unwrap();
        },
    );

    // Each run's digest list holds exactly its own recall (no global drain).
    let a_entries = coordinator.recall_digests_for_run(&a_id);
    let b_entries = coordinator.recall_digests_for_run(&b_id);
    assert_eq!(a_entries.len(), 1, "run A recorded one recall");
    assert_eq!(b_entries.len(), 1, "run B recorded one recall");
    let a = a_entries[0].clone();
    let b = b_entries[0].clone();
    let qa = blake3::hash(b"alpha query").to_hex().to_string();
    let qb = blake3::hash(b"beta query").to_hex().to_string();
    assert_eq!(a.query_digest, qa, "A's entry is A's query digest");
    assert_eq!(b.query_digest, qb, "B's entry is B's query digest");
    // No cross-run grab: A's list never holds B's query digest.
    assert!(
        a_entries.iter().all(|e| e.query_digest != qb),
        "run A must not see run B's recall"
    );
    assert!(
        b_entries.iter().all(|e| e.query_digest != qa),
        "run B must not see run A's recall"
    );
    assert!(a.source_count >= 1);
    // Attached WC store => version + watermark are real, not placeholders.
    assert!(
        a.version.is_some(),
        "recall entry must carry a context version"
    );
    assert!(
        a.watermark.is_some(),
        "recall entry must carry a context watermark"
    );

    // Non-drain: reading again does not empty the list (long-lived).
    assert_eq!(
        coordinator.recall_digests_for_run(&a_id).len(),
        1,
        "recall digests are never drained"
    );
    assert_eq!(
        coordinator
            .latest_recall_digest(&a_id)
            .unwrap()
            .query_digest,
        qa
    );
    // Unknown run => None, never fabricated.
    assert!(coordinator.latest_recall_digest("no-such-run").is_none());

    // Graph change: append a second alpha note and re-run the SAME query. The
    // entry list must grow (append, not overwrite) and the content digest must
    // reflect the new graph contents.
    let invocation_a2 = ToolInvocationContext::global(&standard_snapshot())
        .with_run(turn_a.run.clone())
        .with_invocation_id("save-a2");
    coordinator
        .tool()
        .handler
        .execute(
            &serde_json::json!({"command":"save_note","text":"alpha memo addendum about xylophone repair","title":"alpha note 2","sources":[turn_a.user.pin]}),
            &invocation_a2,
        )
        .await
        .unwrap();
    let before = a.content_digest.clone();
    coordinator
        .recall_prefix_with_sources(&run_a_later, "alpha query".into(), None)
        .await
        .unwrap();
    let a_entries2 = coordinator.recall_digests_for_run(&a_id);
    assert_eq!(
        a_entries2.len(),
        2,
        "recall entries append per run, never overwrite"
    );
    assert_ne!(
        a_entries2[1].content_digest, before,
        "a changed graph must produce a different content digest"
    );
    // Run B is still untouched by run A's second recall.
    assert_eq!(coordinator.recall_digests_for_run(&b_id).len(), 1);
}
