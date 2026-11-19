use super::*;
use crate::agent::types::TokenUsage;
use crate::runtime::{
    context::ContextCoordinator,
    execution::*,
    run::{RunEngine, RunKind},
};
use crate::tools::{registry::ToolRegistry, types::*};
use std::sync::atomic::{AtomicUsize, Ordering};

fn create(f: &Fixture, budget: WorkBudget) -> WorkId {
    let mut user = f.user("research the supplied originals");
    user.features = crate::features::standard_snapshot();
    let mut spec = f.spec(&user, CompletionPolicy::OnDelivery);
    spec.mandate.budget = budget;
    f.engine
        .create(
            &user,
            CreateWork {
                operation_id: OperationId::new(),
                spec,
                related_work: None,
            },
        )
        .unwrap()
        .work_id
}
fn reservation(f: &Fixture, id: WorkId) -> InternalCommand {
    if f.view(id).assignment.is_none() {
        f.internal(
            id,
            InternalAction::Assign {
                session_id: format!("worker-{id}"),
                environment_id: None,
            },
        )
        .unwrap();
    }
    InternalCommand {
        operation_id: OperationId::new(),
        work_id: id,
        expected_revision: f.view(id).revision,
        action: InternalAction::ReserveRound {
            binding: f.view(id).assignment.unwrap(),
            run_id: uuid::Uuid::new_v4().to_string(),
            inputs: f
                .inputs(id)
                .iter()
                .filter(|i| i.status == InputStatus::Pending)
                .map(|i| i.sequence)
                .collect(),
        },
    }
}
pub(super) fn reserve(f: &Fixture, id: WorkId) -> ExecutionInput {
    f.engine
        .reserve_execution(&RunEngine::new(f.runtime.clone()), reservation(f, id))
        .unwrap()
}
pub(super) fn claim(
    f: &Fixture,
    registry: &ToolRegistry,
    input: ExecutionInput,
    tools: Vec<ExecutionTool>,
) -> crate::work::execution::WorkExecutionStart {
    f.engine
        .claim_execution(&RunEngine::new(f.runtime.clone()), registry, input, tools)
        .unwrap()
        .unwrap()
}

pub(super) async fn deliver(
    f: &Fixture,
    start: &crate::work::execution::WorkExecutionStart,
) -> Arc<ContextCoordinator> {
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    context
        .begin_execution(
            &start.input,
            &start.scope.handle(),
            crate::runtime::conversation::ConversationTurnRecord::for_execution(&start.input)
                .unwrap(),
            None,
        )
        .await
        .unwrap();
    context
}

#[test]
fn reservation_replay_and_competing_claims_have_one_start_owner() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let command = reservation(&f, id);
    let runs = RunEngine::new(f.runtime.clone());
    let input = f.engine.reserve_execution(&runs, command.clone()).unwrap();
    assert_eq!(
        input,
        f.engine.reserve_execution(&runs, command.clone()).unwrap()
    );
    assert_eq!(
        runs.get_run(&input.run.run_id).unwrap().unwrap().kind,
        RunKind::Work
    );
    let mut changed = command;
    changed.expected_revision += 1;
    assert!(matches!(
        f.engine.reserve_execution(&runs, changed),
        Err(WorkError::IdempotencyConflict)
    ));
    let barrier = Arc::new(Barrier::new(3));
    let threads = (0..2)
        .map(|_| {
            let (engine, runtime, input, barrier) = (
                f.engine.clone(),
                f.runtime.clone(),
                input.clone(),
                barrier.clone(),
            );
            std::thread::spawn(move || {
                barrier.wait();
                engine
                    .claim_execution(
                        &RunEngine::new(runtime),
                        &ToolRegistry::new(),
                        input,
                        vec![],
                    )
                    .unwrap()
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    let starts = threads
        .into_iter()
        .filter_map(|thread| thread.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1);
    assert_eq!(f.view(id).usage.open_segments, 1);
    drop(starts);
}

#[test]
fn run_reservation_rejects_another_store_without_partial_work_commit() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let command = reservation(&f, id);
    let before = f.view(id);
    let other = tempfile::tempdir().unwrap();
    let other_runtime = Arc::new(RuntimeStore::open(other.path()).unwrap());
    assert!(f
        .engine
        .reserve_execution(&RunEngine::new(other_runtime), command)
        .is_err());
    assert_eq!(f.view(id).revision, before.revision);
    assert!(f.view(id).active_run.is_none());
}

#[tokio::test]
async fn input_notice_recovers_lost_delivery_ack_and_remains_non_authoritative() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let input = reserve(&f, id);
    let registry = ToolRegistry::new();
    let start = claim(&f, &registry, input.clone(), vec![]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let turn = crate::runtime::conversation::ConversationTurnRecord::for_execution(&input).unwrap();
    f.engine.store.fail_commit_ack.store(true, Ordering::SeqCst);
    assert!(context
        .begin_execution(&input, &start.scope.handle(), turn.clone(), None)
        .await
        .is_err());
    // The history and delivery receipt committed, but acknowledgement was lost.
    // Repair uses the existing frame even while new dispatch is closed.
    start
        .scope
        .handle()
        .inputs_delivered(
            f.engine
                .store
                .require::<ExecutionRound>(&super::super::store::round_key(id, &input.run.run_id))
                .unwrap()
                .value
                .history
                .unwrap(),
        )
        .await
        .unwrap();
    let history = context.history(&input.run.thread_id, 0, 10).await.unwrap();
    assert_eq!(history.entries.len(), 1);
    assert_eq!(
        history.entries[0].history.as_ref().unwrap().kind,
        HistoryKind::Notice
    );
    let worker_user = UserAuthority::from_local_input(
        history.entries[0].pin.clone(),
        crate::features::standard_snapshot(),
    );
    assert!(matches!(
        f.engine.command(
            &worker_user,
            WorkCommand {
                operation_id: OperationId::new(),
                work_id: id,
                expected_revision: f.view(id).revision,
                action: UserAction::Pause
            }
        ),
        Err(WorkError::Unauthorized)
    ));
    assert_eq!(f.inputs(id)[0].status, InputStatus::Pending);
    assert_eq!(
        context
            .restore_window(&input.run.thread_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let projected = context.conversation(&input.run.thread_id).await.unwrap();
    assert!(matches!(
        projected[0].items[0].content,
        crate::runtime::conversation::ConversationItemContent::Notice { .. }
    ));
    assert!(f
        .runtime
        .ensure_chat_session(&input.run.thread_id, "chat")
        .await
        .is_err());
    assert!(f
        .runtime
        .clear_conversation_turns(&input.run.thread_id)
        .await
        .is_err());
    assert!(f
        .runtime
        .commit_session_undo(&input.run.thread_id, &input.run.run_id, None)
        .await
        .is_err());
    start.scope.handle().finish_active(12).await.unwrap();
    drop(start);
    drop(context);
    let f = f.reopen();
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    assert_eq!(
        context
            .restore_window(&input.run.thread_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(f.view(id).usage.active_ms, 12);
    assert_eq!(
        f.engine.active_segments(id, None, 10).unwrap().items[0].elapsed_ms,
        Some(12)
    );
}

struct Count(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl ToolHandler for Count {
    async fn execute(
        &self,
        _: &serde_json::Value,
        _: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(serde_json::json!({"read":true}))
    }
}
fn read_tool(name: &str, handler: Arc<dyn ToolHandler>) -> Tool {
    Tool {
        name: name.into(),
        description: "read authorized test material".into(),
        input_schema: serde_json::json!({"type":"object"}),
        output_schema: serde_json::json!({}),
        feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).unwrap(),
        effect: ToolEffectContract::read_only(),
        memory_exposure: MemoryExposureContract::none(),
        handler,
    }
}
#[tokio::test]
async fn old_snapshot_requires_authority_and_cannot_dispatch_after_pause() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let input = reserve(&f, id);
    let registry = ToolRegistry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let start = claim(
        &f,
        &registry,
        input.clone(),
        vec![ExecutionTool::read_only(read_tool("read", Arc::new(Count(calls.clone())))).unwrap()],
    );
    let delivered = deliver(&f, &start).await;
    let handle = start.scope.handle();
    let snapshot = registry.execution_snapshot(&handle);
    let invocation = ToolInvocationContext::new(handle.scope(), handle.features())
        .with_run(input.run.clone())
        .with_execution(Some(handle.clone()));
    assert!(
        snapshot
            .execute("read", &serde_json::json!({}), &invocation)
            .await
            .unwrap()
            .success
    );
    let restored_run = serde_json::from_value(serde_json::to_value(&input.run).unwrap()).unwrap();
    let forged =
        ToolInvocationContext::new(handle.scope(), handle.features()).with_run(restored_run);
    assert!(
        !snapshot
            .execute("read", &serde_json::json!({}), &forged)
            .await
            .unwrap()
            .success
    );
    let permit = handle
        .model_call(1, ModelCallKind::Task, 5, 50)
        .await
        .unwrap();
    f.command(id, UserAction::Pause).unwrap();
    // A real response remains accountable after the stop, but no new action is admitted.
    permit
        .settle(Some(TokenUsage {
            input_tokens: 5,
            output_tokens: 10,
            total_tokens: 15,
            ..Default::default()
        }))
        .await
        .unwrap();
    assert!(handle
        .model_call(2, ModelCallKind::Checkpoint, 5, 50)
        .await
        .is_err());
    assert!(
        !snapshot
            .execute("read", &serde_json::json!({}), &invocation)
            .await
            .unwrap()
            .success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.view(id).usage.total_tokens, 15);
    handle.finish_active(3).await.unwrap();
    start.scope.revoke();
    assert!(
        !snapshot
            .execute("read", &serde_json::json!({}), &invocation)
            .await
            .unwrap()
            .success
    );
    drop(delivered);
}

#[tokio::test]
async fn missing_usage_and_open_active_time_are_retained_across_reopen() {
    let f = Fixture::new();
    let id = create(
        &f,
        WorkBudget {
            max_tokens: Some(10000),
            max_active_ms: Some(10000),
            ..Default::default()
        },
    );
    let input = reserve(&f, id);
    let start = claim(&f, &ToolRegistry::new(), input.clone(), vec![]);
    let delivered = deliver(&f, &start).await;
    let handle = start.scope.handle();
    handle
        .model_call(1, ModelCallKind::Task, 10, 100)
        .await
        .unwrap()
        .settle(None)
        .await
        .unwrap();
    assert!(handle
        .model_call(2, ModelCallKind::Task, 10, 100)
        .await
        .is_err());
    assert_eq!(f.view(id).usage.unsettled_calls, 1);
    f.internal(
        id,
        InternalAction::FinishRound {
            binding: input.run.work.unwrap(),
            run_id: input.run.run_id,
            outcome: RoundOutcome::Interrupted,
        },
    )
    .unwrap();
    drop(handle);
    drop(start);
    drop(delivered);
    let f = f.reopen();
    f.command(id, UserAction::Retry).unwrap();
    let view = f.view(id);
    assert!(view.recovery.contains(&RecoveryReason::UsageUncertain));
    assert_eq!(view.usage.open_segments, 1);
    assert_eq!(view.usage.reserved_tokens, 110);
    let calls = f.engine.usage_calls(id, None, 10).unwrap().items;
    assert_eq!(calls.len(), 1);
    let call_id = calls[0].call.id.clone();
    let run_id = calls[0].call.run_id.clone();

    assert!(matches!(
        f.engine
            .reserve_execution(&RunEngine::new(f.runtime.clone()), reservation(&f, id)),
        Err(WorkError::UsageUncertain)
    ));
    let round = Round {
        binding: f.view(id).assignment.unwrap(),
        id: run_id.clone(),
        inputs: vec![],
    };
    let evidence = f.history(
        HistoryKind::Notice,
        Some(&round),
        vec![],
        "verified model receipt and active timer",
    );
    f.engine
        .reconcile_usage(
            id,
            &run_id,
            super::super::usage::UsageResolution::Model {
                call_id: call_id.clone(),
                actual: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 3,
                    total_tokens: 13,
                    ..Default::default()
                },
            },
            evidence.clone(),
        )
        .unwrap();
    assert!(f
        .view(id)
        .recovery
        .contains(&RecoveryReason::UsageUncertain));
    f.engine
        .reconcile_usage(
            id,
            &run_id,
            super::super::usage::UsageResolution::Active { elapsed_ms: 25 },
            evidence.clone(),
        )
        .unwrap();
    assert!(!f
        .view(id)
        .recovery
        .contains(&RecoveryReason::UsageUncertain));
    assert_eq!(f.view(id).usage.total_tokens, 13);
    assert_eq!(
        f.engine.usage_calls(id, None, 10).unwrap().items[0].resolution_source,
        Some(evidence)
    );
}

#[tokio::test]
async fn uncapped_unknown_usage_is_recorded_without_inventing_a_limit() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let start = claim(&f, &ToolRegistry::new(), reserve(&f, id), vec![]);
    let delivered = deliver(&f, &start).await;
    let handle = start.scope.handle();
    handle
        .model_call(1, ModelCallKind::Task, 10, 20)
        .await
        .unwrap()
        .settle(None)
        .await
        .unwrap();
    handle
        .model_call(2, ModelCallKind::Checkpoint, 10, 20)
        .await
        .unwrap()
        .settle(Some(TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            total_tokens: 12,
            ..Default::default()
        }))
        .await
        .unwrap();
    assert_eq!(f.view(id).usage.model_calls, 2);
    assert_eq!(f.view(id).usage.unsettled_calls, 1);
    handle.finish_active(7).await.unwrap();
    drop(delivered);
}

struct TestAdapter<M>(M);
#[async_trait::async_trait]
impl<M> crate::llm::providers::LlmAdapter for TestAdapter<M>
where
    M: rig_core::completion::CompletionModel + 'static,
    M::StreamingResponse: Clone
        + Unpin
        + Send
        + Sync
        + serde::Serialize
        + serde::de::DeserializeOwned
        + rig_core::completion::GetTokenUsage
        + 'static,
{
    fn provider(&self) -> crate::llm::types::ProviderId {
        crate::llm::types::ProviderId::OpenAi
    }
    async fn chat(
        &self,
        _: &crate::llm::registry::RoutedModel<'_>,
        _: &str,
        _: crate::llm::types::ChatRequest,
    ) -> anyhow::Result<crate::llm::types::AssistantMessage> {
        anyhow::bail!("not used")
    }
    async fn run_agent(
        &self,
        _: &crate::llm::registry::RoutedModel<'_>,
        _: &str,
        params: crate::llm::providers::agent_loop::AgentRunParams,
        driver: &dyn miumiu_contracts::agent_loop::AgentLoop,
    ) -> anyhow::Result<crate::llm::providers::agent_loop::AgentRunOutput> {
        crate::llm::providers::agent_loop::run_with_driver(self.0.clone(), params, driver).await
    }
}
pub(super) async fn sessions<M>(
    f: &Fixture,
    work: &Arc<crate::work::WorkRuntime>,
    context: Arc<ContextCoordinator>,
    tools: Arc<ToolRegistry>,
    model: M,
) -> (
    crate::runtime::chat_runtime::SessionRuntime,
    crate::llm::providers::LlmAdapterRegistration,
)
where
    M: rig_core::completion::CompletionModel + 'static,
    M::StreamingResponse: Clone
        + Unpin
        + Send
        + Sync
        + serde::Serialize
        + serde::de::DeserializeOwned
        + rig_core::completion::GetTokenUsage
        + 'static,
{
    let cfg = serde_json::from_value(serde_json::json!({
        "providers":{"openai":{"apiKey":"test-only"}},
        "routing":{"general":{"provider":"openai","model":"work-test"},"chat":{"provider":"openai","model":"work-test"}}
    }))
    .unwrap();
    let catalog = serde_json::from_value(serde_json::json!([{
        "id":"work-test","provider":"openai","name":"work-test",
        "limit":{"context":32768,"output":2048},
        "capabilities":{"tools":true,"reasoning":false,"attachment":false,"modalities":{"input":["text"],"output":["text"]}}
    }])).unwrap();
    let registry = Arc::new(crate::llm::registry::Registry::build(catalog, &cfg).unwrap());
    let adapters = Arc::new(crate::llm::providers::LlmAdapterRegistry::new());
    let lease = adapters.register(Arc::new(TestAdapter(model))).unwrap();
    let router = Arc::new(crate::llm::router::LlmRouter::with_adapters(
        registry, adapters,
    ));
    let prompts = Arc::new(crate::agent::prompt::PromptRuntime::new());
    let builder = Arc::new(crate::agent::factory::AgentFactory::new(
        router.clone(),
        tools.clone(),
        prompts.clone(),
        Arc::new(crate::features::standard_snapshot()),
        Default::default(),
    ));
    let harness = crate::harness::AttemptCoordinator::new(
        f.runtime.clone(),
        std::path::PathBuf::new(),
        std::path::PathBuf::new(),
        &crate::features::standard_snapshot(),
        false,
        String::new(),
        &[],
    );
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    harness.configure(router, tools, crate::features::standard_snapshot(), false);
    harness.restore(&context, &runs, Some(work)).await.unwrap();
    let runtime = crate::runtime::chat_runtime::SessionRuntime::new(
        builder,
        crate::runtime::chat_runtime::SessionRuntimeDependencies {
            harness,
            store: f.runtime.clone(),
            memory: None,
            context: Some(context),
            run_engine: runs,
            prompts,
            metrics: Arc::new(crate::runtime::metrics::Metrics::new()),
            memory_wakeup_tx: None,
        },
        4,
    );
    (runtime, lease)
}

#[tokio::test]
async fn session_worker_and_checkpoint_share_cumulative_budget_and_restore_as_work() {
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
    let f = Fixture::new();
    let id = create(
        &f,
        WorkBudget {
            max_model_calls: Some(2),
            ..Default::default()
        },
    );
    let input = reserve(&f, id);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();

    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::text(
                r#"{"goal":"research originals","constraints":[],"progress":[],"next_step":"read sources"}"#,
            ),
            MockStreamEvent::final_response_with_total_tokens(100),
        ],
        vec![
            MockStreamEvent::text("research result for review"),
            MockStreamEvent::final_response_with_total_tokens(80),
        ],
        vec![
            MockStreamEvent::text("ordinary chat reply"),
            MockStreamEvent::final_response_with_total_tokens(25),
        ],
    ]);
    let tools = Arc::new(ToolRegistry::new());
    let start = claim(&f, &tools, input.clone(), vec![]);
    context
        .begin_execution(
            &input,
            &start.scope.handle(),
            crate::runtime::conversation::ConversationTurnRecord::for_execution(&input).unwrap(),
            None,
        )
        .await
        .unwrap();
    assert!(context
        .request_compaction(&input.run.thread_id)
        .await
        .unwrap());
    let work = f.work_runtime();
    let (sessions, _lease) =
        sessions(&f, &work, context.clone(), tools.clone(), model.clone()).await;
    assert!(sessions
        .try_create_session(&input.run.thread_id)
        .await
        .is_err());
    sessions.run_work(start).await.unwrap();
    assert_eq!(model.request_count(), 2);
    assert!(model.requests().iter().all(|r| r.max_tokens.is_some()));
    assert_eq!(f.view(id).usage.model_calls, 2);
    assert_eq!(f.view(id).usage.total_tokens, 180);
    assert_eq!(f.view(id).usage.open_segments, 0);
    assert!(f.view(id).outcome.is_none());
    let stored = RunEngine::new(f.runtime.clone())
        .get_run(&input.run.run_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.kind, RunKind::Work);
    assert_eq!(stored.status, crate::runtime::run::RunStatus::Completed);
    f.internal(
        id,
        InternalAction::FinishRound {
            binding: input.run.work.unwrap(),
            run_id: input.run.run_id.clone(),
            outcome: RoundOutcome::Succeeded,
        },
    )
    .unwrap();
    assert!(f.view(id).recovery.contains(&RecoveryReason::MissingReport));
    f.command(id, UserAction::Retry).unwrap();
    assert!(matches!(
        f.engine
            .reserve_execution(&RunEngine::new(f.runtime.clone()), reservation(&f, id)),
        Err(WorkError::BudgetExhausted)
    ));
    assert_eq!(model.request_count(), 2);
    let projected = context.conversation(&input.run.thread_id).await.unwrap();
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].run_kind, RunKind::Work);
    assert!(matches!(
        projected[0].items[0].content,
        crate::runtime::conversation::ConversationItemContent::Notice { .. }
    ));
    let restored = context.restore_window(&input.run.thread_id).await.unwrap();
    assert!(serde_json::to_string(&restored)
        .unwrap()
        .contains("research result for review"));
    // The same factory still runs an ordinary chat with its normal user history.
    let normal = sessions.try_create_session("normal").await.unwrap();
    assert!(normal
        .feature_snapshot()
        .contains_feature_id(crate::features::WORKSPACE_READ));
    assert!(normal
        .agent
        .prompt_with_context("forged work run", input.run.clone())
        .await
        .is_err());
    assert_eq!(model.request_count(), 2);
    normal.run_turn("ordinary chat input").await.unwrap();
    assert_eq!(model.request_count(), 3);
    assert_eq!(f.view(id).usage.model_calls, 2);
    let chat = context.conversation("normal").await.unwrap();
    assert_eq!(chat[0].run_kind, RunKind::Chat);
    assert!(matches!(
        chat[0].items[0].content,
        crate::runtime::conversation::ConversationItemContent::UserMessage { .. }
    ));
}

struct PauseThenNested {
    engine: Arc<WorkEngine>,
    user: UserAuthority,
    id: WorkId,
}
#[async_trait::async_trait]
impl ToolHandler for PauseThenNested {
    async fn execute(
        &self,
        input: &serde_json::Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let state = self.engine.store.work(self.id)?;
        self.engine.command(
            &self.user,
            WorkCommand {
                operation_id: OperationId::new(),
                work_id: self.id,
                expected_revision: state.revision,
                action: UserAction::Pause,
            },
        )?;
        let nested = invocation
            .tool_snapshot()
            .unwrap()
            .execute("read", input, invocation)
            .await?;
        Ok(serde_json::json!({"nested_dispatched":nested.success}))
    }
}
#[tokio::test]
async fn nested_dispatch_and_context_operations_use_the_same_restricted_grant() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let input = reserve(&f, id);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let tools = vec![
        ExecutionTool::read_only(read_tool("read", Arc::new(Count(reads.clone())))).unwrap(),
        ExecutionTool::read_only(read_tool(
            "nested",
            Arc::new(PauseThenNested {
                engine: f.engine.clone(),
                user: f.user("pause nested operation"),
                id,
            }),
        ))
        .unwrap(),
        ExecutionTool::context(context.tool(), BTreeSet::from(["inspect".to_string()])).unwrap(),
    ];
    let registry = ToolRegistry::new();
    let start = claim(&f, &registry, input.clone(), tools);
    let delivered = deliver(&f, &start).await;
    let handle = start.scope.handle();
    let snapshot = registry.execution_snapshot(&handle);
    let invocation = ToolInvocationContext::new(handle.scope(), handle.features())
        .with_run(input.run.clone())
        .with_execution(Some(handle.clone()));
    let tool = snapshot.get("context").unwrap();
    let commands = tool.input_schema["properties"]["request"]["anyOf"]
        .as_array()
        .unwrap();
    assert_eq!(commands.len(), 1);
    let denied = snapshot
        .execute(
            "context",
            &serde_json::json!({"request":{"command":"save_note","text":"not granted"}}),
            &invocation,
        )
        .await
        .unwrap();
    assert_eq!(denied.outcome, ToolOutcome::RejectedBeforeDispatch);
    let nested = snapshot
        .execute("nested", &serde_json::json!({}), &invocation)
        .await
        .unwrap();
    assert!(nested.success);
    assert_eq!(nested.output["nested_dispatched"], false);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    // The bridge's repeated call also has to pass the old snapshot's gate.
    use rig_core::tool::ToolDyn;
    let bridge =
        crate::tools::rig_bridge::MiumiuTool::new(snapshot.clone(), &snapshot.get("read").unwrap())
            .with_run_context(input.run);
    let response = bridge.call("{}".into()).await.unwrap();
    assert!(response.contains("error"));
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    handle.finish_active(1).await.unwrap();
    drop(delivered);
}

#[tokio::test]
async fn uncertain_reservation_and_invalid_grants_cannot_start_a_model() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let command = reservation(&f, id);
    let run_id = match &command.action {
        InternalAction::ReserveRound { run_id, .. } => run_id.clone(),
        _ => unreachable!(),
    };
    let runs = RunEngine::new(f.runtime.clone());
    f.engine.store.fail_commit_ack.store(true, Ordering::SeqCst);
    assert!(matches!(
        f.engine.reserve_execution(&runs, command.clone()),
        Err(WorkError::CommitUnknown { .. })
    ));
    let visible = runs.reserved_input(&run_id).unwrap();
    let registry = ToolRegistry::new();
    assert!(f
        .engine
        .claim_execution(&runs, &registry, visible.clone(), vec![])
        .is_err());
    let input = f.engine.reserve_execution(&runs, command).unwrap();
    let mut changed = input.clone();
    changed.control_revision += 1;
    assert!(f
        .engine
        .claim_execution(&runs, &registry, changed, vec![])
        .is_err());
    let mut unsafe_tool = read_tool("read", Arc::new(Count(Arc::new(AtomicUsize::new(0)))));
    unsafe_tool.effect = ToolEffectContract::default();
    assert!(f
        .engine
        .claim_execution(
            &runs,
            &registry,
            input.clone(),
            vec![ExecutionTool {
                operation: None,
                tool: unsafe_tool,
                commands: None
            }]
        )
        .is_err());
    let start = claim(&f, &registry, input.clone(), vec![]);
    let handle = start.scope.handle();
    assert!(handle
        .model_call(1, ModelCallKind::Task, 10, 100)
        .await
        .is_err());
    assert_eq!(f.view(id).usage.model_calls, 0);
    let context = deliver(&f, &start).await;
    handle
        .model_call(1, ModelCallKind::Task, 10, 100)
        .await
        .unwrap()
        .settle(Some(TokenUsage {
            input_tokens: 10,
            output_tokens: 1,
            total_tokens: 11,
            ..Default::default()
        }))
        .await
        .unwrap();
    handle.finish_active(1).await.unwrap();
    drop(start);
    assert!(handle
        .model_call(2, ModelCallKind::Task, 10, 100)
        .await
        .is_err());
    drop(context);
}

#[tokio::test]
async fn effective_defaults_and_cumulative_usage_survive_delivery_reopen_and_new_assignment() {
    let mut f = Fixture::new();
    f.engine = Arc::new(
        WorkEngine::with_budget(
            f.runtime.clone(),
            f.db.clone(),
            "local-user",
            WorkBudget {
                max_model_calls: Some(2),
                max_tokens: Some(99999),
                max_active_ms: Some(30000),
            },
        )
        .unwrap(),
    );
    let id = create(
        &f,
        WorkBudget {
            max_tokens: Some(12345),
            ..Default::default()
        },
    );
    assert_eq!(
        f.view(id).spec.definition.mandate.budget,
        WorkBudget {
            max_model_calls: Some(2),
            max_tokens: Some(12345),
            max_active_ms: Some(30000)
        }
    );
    let mut previous_binding = None;
    for cycle in 1..=2 {
        let input = reserve(&f, id);
        if let Some(previous) = previous_binding {
            assert_ne!(input.run.work.unwrap().assignment_id, previous);
        }
        previous_binding = Some(input.run.work.unwrap().assignment_id);
        let mut start = claim(&f, &ToolRegistry::new(), input.clone(), vec![]);
        let context = deliver(&f, &start).await;
        let handle = start.scope.handle();
        handle
            .model_call(1, ModelCallKind::Task, 10, 100)
            .await
            .unwrap()
            .settle(Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 30,
                total_tokens: 40,
                ..Default::default()
            }))
            .await
            .unwrap();
        let round = Round {
            binding: input.run.work.unwrap(),
            id: input.run.run_id,
            inputs: input.inputs.iter().map(|i| i.input_id).collect(),
        };
        f.propose(&round, f.report(&round, ReportNext::Deliver, vec![]))
            .unwrap();
        assert!(handle
            .model_call(2, ModelCallKind::Task, 10, 100)
            .await
            .is_err());
        start.run.complete().await.unwrap();
        handle.finish_active(5).await.unwrap();
        f.finish(&round, RoundOutcome::Succeeded).unwrap();
        assert_eq!(f.view(id).phase, WorkPhase::Completed);
        assert_eq!(f.view(id).usage.model_calls, cycle);
        let mut user = f.user("continue this completed work");
        user.features = crate::features::standard_snapshot();
        f.command_as(id, &user, UserAction::Reopen { spec: None })
            .unwrap();
        assert_eq!(f.view(id).cycle_no, cycle + 1);
        drop(context);
    }
    assert_eq!(f.view(id).usage.total_tokens, 80);
    assert_eq!(f.view(id).usage.active_ms, 10);
    assert!(matches!(
        f.engine
            .reserve_execution(&RunEngine::new(f.runtime.clone()), reservation(&f, id)),
        Err(WorkError::BudgetExhausted)
    ));
}

#[test]
fn chat_and_work_compete_for_one_durable_session_owner() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let command = reservation(&f, id);
    let session = format!("worker-{id}");
    let barrier = Arc::new(Barrier::new(3));
    let chat = {
        let (runtime, session, barrier) = (f.runtime.clone(), session.clone(), barrier.clone());
        std::thread::spawn(move || {
            barrier.wait();
            runtime.claim_chat_session(&session).is_ok()
        })
    };
    let work = {
        let (engine, runtime, barrier) = (f.engine.clone(), f.runtime.clone(), barrier.clone());
        std::thread::spawn(move || {
            barrier.wait();
            engine
                .reserve_execution(&RunEngine::new(runtime), command)
                .is_ok()
        })
    };
    barrier.wait();
    let chat_won = chat.join().unwrap();
    let work_won = work.join().unwrap();
    assert_ne!(chat_won, work_won);
    assert_eq!(
        f.runtime.work_session_owner(&session).unwrap(),
        work_won.then_some(id)
    );
    assert_eq!(f.view(id).active_run.is_some(), work_won);
}

#[tokio::test]
async fn child_lease_shares_limits_and_revocation_with_only_the_requested_tools() {
    let f = Fixture::new();
    let id = create(
        &f,
        WorkBudget {
            max_model_calls: Some(1),
            max_tokens: Some(500),
            ..Default::default()
        },
    );
    let registry = ToolRegistry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let input = reserve(&f, id);
    let start = claim(
        &f,
        &registry,
        input,
        vec![
            ExecutionTool::source(read_tool("project_read", Arc::new(Count(calls.clone()))))
                .unwrap(),
            ExecutionTool::read_only(read_tool("work_report", Arc::new(Count(calls.clone()))))
                .unwrap(),
        ],
    );
    let _context = deliver(&f, &start).await;
    let root = start.scope.handle();
    for denied in [
        "shell",
        "project_write",
        "work_report",
        "action_bound_write",
    ] {
        assert!(root
            .child("other", &BTreeSet::from([denied.to_string()]))
            .is_err());
    }
    let child = root
        .child(
            "bounded-child",
            &BTreeSet::from(["project_read".to_string()]),
        )
        .unwrap();
    assert!(child.child("recursive", &BTreeSet::new()).is_err());
    let tools = registry.execution_snapshot(&child);
    assert_eq!(tools.list_tools().len(), 1);
    let call = ToolInvocationContext::new(child.scope(), child.features())
        .with_run(child.run().clone())
        .with_execution(Some(child.clone()));
    assert!(
        tools
            .execute("project_read", &serde_json::json!({}), &call)
            .await
            .unwrap()
            .success
    );
    for name in ["action_bound_write", "project_write", "shell"] {
        let denial = tools
            .execute(name, &serde_json::json!({}), &call)
            .await
            .unwrap();
        assert_eq!(denial.outcome, ToolOutcome::RejectedBeforeDispatch);
    }
    child
        .model_call(1, ModelCallKind::Delegate, 10, 20)
        .await
        .unwrap()
        .settle(None)
        .await
        .unwrap();
    let retry = root.child("new-child", &BTreeSet::new()).unwrap();
    assert!(retry
        .model_call(1, ModelCallKind::Planner, 10, 20)
        .await
        .is_err());
    assert!(root
        .model_call(2, ModelCallKind::Task, 10, 20)
        .await
        .is_err());
    assert_eq!(f.view(id).usage.model_calls, 1);
    assert_eq!(f.view(id).usage.unsettled_calls, 1);
    f.command(id, UserAction::Pause).unwrap();
    assert!(
        !tools
            .execute("project_read", &serde_json::json!({}), &call)
            .await
            .unwrap()
            .success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

fn authorized_graph_work(f: &Fixture) -> WorkId {
    let mut user = f.user("owned graph");
    user.features = crate::features::standard_snapshot();
    let mut spec = f.spec(&user, CompletionPolicy::HumanReview);
    spec.mandate.orchestration.insert(WorkOrchestration::Graph);
    f.engine
        .create(
            &user,
            CreateWork {
                operation_id: OperationId::new(),
                spec,
                related_work: None,
            },
        )
        .unwrap()
        .work_id
}

#[tokio::test]
async fn child_creation_replay_preserves_one_plan_and_rejects_conflicting_input() {
    use crate::runtime::graph::{executor::*, model::*, GraphEngine, GraphRunRequest, GraphStore};
    struct NoDispatch;
    #[async_trait::async_trait]
    impl GraphNodeExecutor for NoDispatch {
        async fn execute(
            &self,
            _: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            panic!("creation must not dispatch")
        }
    }
    let f = Fixture::new();
    let id = authorized_graph_work(&f);
    let input = reserve(&f, id);
    let start = claim(&f, &ToolRegistry::new(), input.clone(), vec![]);
    let _context = deliver(&f, &start).await;
    let root = start.scope.handle();
    let lease = root.child("child-run", &BTreeSet::new()).unwrap();
    let owner = WorkGraphOwner {
        tool_roles: None,
        binding: input.run.work.unwrap(),
        root_run_id: input.run.run_id.clone(),
        invocation_id: "call-a".into(),
        tools: BTreeSet::new(),
        mode: WorkOrchestration::Graph,
        spec_revision: input.spec_revision,
        control_revision: input.control_revision,
        environment_id: input.environment_id.clone(),
        request_digest: "initial".into(),
    };
    let store = GraphStore::new(f.runtime.clone());
    let engine = GraphEngine::new(store.clone(), Arc::new(NoDispatch));
    let graph=serde_json::from_value(serde_json::json!({"graphId":"check","entryNodeId":"a","terminalNodeIds":["a"],"nodes":[{"nodeId":"a","kind":"approval","prompt":"approve?"}]})).unwrap();
    let mut request = GraphRunRequest::new("worker", graph, serde_json::json!({}));
    request.run_id = Some("child-run".into());
    let owned = engine.clone().with_work(owner.clone(), lease.clone());
    let original = owned.create_run(request.clone()).await.unwrap();
    let replay = owned.create_run(request.clone()).await.unwrap();
    assert_eq!(original, replay);
    assert_eq!(store.work_children(id, 1).unwrap().len(), 1);
    assert_eq!(store.list_plans("child-run").unwrap().len(), 1);
    let mut conflict = owner;
    conflict.request_digest = "different".into();
    assert!(engine
        .clone()
        .with_work(conflict, lease)
        .create_run(request)
        .await
        .is_err());
    assert!(engine.resume("child-run").await.is_err());
    assert!(engine.cancel("child-run").await.is_err());
    assert!(engine
        .recover_incomplete()
        .await
        .unwrap()
        .resumable_run_ids
        .is_empty());
}

#[tokio::test]
async fn work_goal_and_authorized_sources_survive_a_real_plan_revision() {
    use crate::runtime::graph::{
        executor::*, model::*, planner::GraphPlannerError, GraphEngine, GraphPlanner, GraphStore,
        InitialPlanRequest, ReplanRequest, ReplanResult,
    };
    struct Planner {
        inputs: std::sync::Mutex<Vec<PlannerContext>>,
        graph: GraphDefinition,
        replacement: GraphDefinition,
    }
    #[async_trait::async_trait]
    impl GraphPlanner for Planner {
        async fn plan(
            &self,
            req: InitialPlanRequest,
        ) -> Result<GraphDefinition, GraphPlannerError> {
            assert_eq!(req.goal, req.context.goal);
            self.inputs.lock().unwrap().push(req.context);
            Ok(self.graph.clone())
        }
        async fn replan(&self, req: ReplanRequest) -> Result<ReplanResult, GraphPlannerError> {
            assert!(matches!(req.cause, ReplanCause::ExecutionFailure { .. }));
            assert_eq!(req.failed_execution.as_ref().unwrap().node_id, "bad");
            assert!(req
                .completed_executions
                .iter()
                .any(|e| e.node_id == "prefix"));
            self.inputs.lock().unwrap().push(req.context);
            Ok(ReplanResult {
                graph: self.replacement.clone(),
                explanation: "Replace the failed step".into(),
            })
        }
    }
    struct Executor(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl GraphNodeExecutor for Executor {
        async fn execute(
            &self,
            req: NodeExecutionRequest,
        ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.0.lock().unwrap().push(req.node.node_id.clone());
            if req.node.node_id == "bad" {
                Err(NodeExecutionFailure::permanent(
                    "bad_input",
                    "replan this step",
                ))
            } else {
                Ok(NodeExecutionOutput {
                    output: serde_json::json!({"ok":true}),
                    ..Default::default()
                })
            }
        }
    }
    let f = Fixture::new();
    let input = reserve(&f, authorized_graph_work(&f));
    let start = claim(&f, &ToolRegistry::new(), input.clone(), vec![]);
    let _context = deliver(&f, &start).await;
    let child = start
        .scope
        .handle()
        .child("revision-child", &BTreeSet::new())
        .unwrap();
    let owner = WorkGraphOwner {
        tool_roles: Some(Default::default()),
        binding: input.run.work.unwrap(),
        root_run_id: input.run.run_id.clone(),
        invocation_id: "review".into(),
        tools: BTreeSet::new(),
        mode: WorkOrchestration::Graph,
        spec_revision: input.spec_revision,
        control_revision: input.control_revision,
        environment_id: input.environment_id.clone(),
        request_digest: "review".into(),
    };
    let graph = |leaf: &str| {
        serde_json::from_value::<GraphDefinition>(serde_json::json!({
      "graphId":"generated-id","entryNodeId":"prefix","terminalNodeIds":[leaf],
      "nodes":[{"nodeId":"prefix","kind":"restrictedAgent","prompt":"check originals","effectClass":"pure","outputSchema":{"type":"object"}},
               {"nodeId":leaf,"kind":"restrictedAgent","prompt":"compare","effectClass":"pure","outputSchema":{"type":"object"}}],
      "edges":[{"edgeId":"next","fromNodeId":"prefix","toNodeId":leaf}]
    })).unwrap()
    };
    let planner = Arc::new(Planner {
        inputs: Default::default(),
        graph: graph("bad"),
        replacement: graph("fixed"),
    });
    let store = GraphStore::new(f.runtime.clone());
    let executor = Arc::new(Executor(Default::default()));
    let engine = GraphEngine::new(store.clone(), executor.clone())
        .with_work(owner, child)
        .with_planner(planner.clone());
    let goal = "Compare the two supplied sources";
    let pins = input.sources();
    assert!(!pins.is_empty());
    let first = engine
        .create_planned_work(goal.into(), pins.clone())
        .await
        .unwrap();
    let second = engine.drive_work(&first.run_id).await.unwrap();
    assert_eq!(second.status, GraphRunStatus::Completed, "{second:?}");
    assert_eq!(second.active_plan_revision, 2);
    assert_eq!(*executor.0.lock().unwrap(), vec!["prefix", "bad", "fixed"]);
    drop(engine);
    drop(store);
    drop(start);
    drop(_context);
    let f = f.reopen();
    let store = GraphStore::new(f.runtime.clone());
    let durable = store.get_run(&second.run_id).unwrap().unwrap().value;
    assert_eq!(durable.context.goal, goal);
    assert_eq!(durable.context.references, pins);
    let plans = store.list_plans(&durable.run_id).unwrap();
    assert_eq!(plans.len(), 2);
    assert!(plans.iter().all(|p| p.value.context_refs == pins));
    let seen = planner.inputs.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(store.list_node_executions(&second.run_id).unwrap().len(), 3);
    assert!(seen
        .iter()
        .all(|c| c.goal == goal && c.references == pins && c.records.is_empty()));
}
