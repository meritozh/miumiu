use super::*;
use crate::agent::types::TokenUsage;
use crate::runtime::{context::ContextCoordinator, execution::*, run::{RunEngine, RunKind}};
use crate::tools::{registry::ToolRegistry, types::*};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) fn create(f: &Fixture, budget: WorkBudget) -> WorkId {
    let mut user = f.user("research the supplied originals");
    user.features = crate::features::standard_snapshot();
    let mut spec = f.spec(&user, CompletionPolicy::OnDelivery);
    spec.mandate.budget = budget;
    create_work(&f.work, &user, OperationId::new(), spec, None).unwrap().work_id
}
fn reservation(f: &Fixture, id: WorkId) -> (WorkId, u64, OperationId, InternalAction) {
    if f.view(id).assignment.is_none() {
        f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: None }).unwrap();
    }
    (id, f.view(id).revision, OperationId::new(), InternalAction::ReserveRound {
        binding: f.view(id).assignment.unwrap(),
        run_id: uuid::Uuid::new_v4().to_string(),
        inputs: f.inputs(id).iter().filter(|i| i.status == InputStatus::Pending).map(|i| i.sequence).collect(),
    })
}
pub(super) fn reserve(f: &Fixture, id: WorkId) -> ExecutionInput {
    let (id, rev, op, action) = reservation(f, id);
    f.work.reserve_execution(&RunEngine::new(f.runtime.clone()), id, rev, op, action).unwrap()
}
pub(super) fn claim(f: &Fixture, registry: &ToolRegistry, input: ExecutionInput, tools: Vec<ExecutionTool>) -> crate::work::execution::WorkExecutionStart {
    f.work.claim_execution(&RunEngine::new(f.runtime.clone()), registry, input, tools, None).unwrap().unwrap()
}
pub(super) async fn deliver(f: &Fixture, start: &crate::work::execution::WorkExecutionStart) -> Arc<ContextCoordinator> {
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    context.begin_execution(&start.input, &start.scope.handle(), crate::runtime::conversation::ConversationTurnRecord::for_execution(&start.input).unwrap(), None).await.unwrap();
    context
}
struct Count(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl ToolHandler for Count {
    async fn execute(&self, _: &serde_json::Value, _: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"read": true}))
    }
}
fn read_tool(name: &str, handler: Arc<dyn ToolHandler>) -> Tool {
    Tool {
        name: name.into(),
        description: "read authorized test material".into(),
        input_schema: json!({"type": "object"}),
        output_schema: json!({}),
        feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).unwrap(),
        effect: ToolEffectContract::read_only(),
        distillable: false,
        handler,
    }
}

/// Connects every route to the same scripted model.
fn test_provider<M>(model: M) -> crate::llm::providers::ConnectModel
where
    M: miumiu_contracts::model::ModelClient + Clone + 'static,
{
    Arc::new(move |_: &crate::llm::registry::RoutedModel, _: &str| {
        Ok(Arc::new(model.clone()) as Arc<dyn miumiu_contracts::model::ModelClient>)
    })
}
/// A router whose `general` and `chat` routes both reach `model`.
pub(super) fn router<M>(model: M) -> Arc<crate::llm::router::LlmRouter>
where
    M: miumiu_contracts::model::ModelClient + Clone + 'static,
{
    let cfg = serde_json::from_value(json!({"providers":{"openai":{"apiKey":"test-only"}},"routing":{"general":{"provider":"openai","model":"work-test"},"chat":{"provider":"openai","model":"work-test"}}})).unwrap();
    let catalog = serde_json::from_value(json!([{"id":"work-test","provider":"openai","name":"work-test","limit":{"context":32768,"output":2048},"capabilities":{"tools":true,"reasoning":false,"attachment":false,"modalities":{"input":["text"],"output":["text"]}}}])).unwrap();
    let registry = Arc::new(crate::llm::registry::Registry::build(catalog, &cfg).unwrap());
    Arc::new(crate::llm::router::LlmRouter::new(registry, [(crate::llm::types::ProviderId::OpenAi, test_provider(model))]))
}
/// The attempt ledger a test shares between the harness and Work, with Work's
/// round guards, as the composition root builds it.
/// A round attempt of the run `run` that drives a Work graph a test makes
/// by hand.
fn round_attempt(run: &str) -> crate::runtime::graph::model::RoundAttempt {
    let attempt = miumiu_contracts::harness::AttemptKey { run_id: run.into(), attempt_id: format!("{run}-attempt"), fence: 1 };
    crate::runtime::graph::model::RoundAttempt { attempt, mode: Default::default() }
}

pub(super) fn ledger(f: &Fixture) -> crate::harness::ledger::AttemptLedger {
    crate::harness::ledger::AttemptLedger::new(f.runtime.shared_state(), Some(Arc::new(crate::work::WorkGuards)))
}
pub(super) async fn sessions<M>(
    f: &Fixture,
    work: &Arc<WorkRuntime>,
    context: Arc<ContextCoordinator>,
    tools: Arc<ToolRegistry>,
    ledger: crate::harness::ledger::AttemptLedger,
    model: M,
) -> Arc<crate::runtime::chat_runtime::SessionRuntime>
where
    M: miumiu_contracts::model::ModelClient + Clone + 'static,
{
    sessions_over(f, work, context, tools, ledger, model, Vec::new()).await
}
/// `sessions` whose harness also routes over `others`.
pub(super) async fn sessions_over<M>(
    f: &Fixture,
    work: &Arc<WorkRuntime>,
    context: Arc<ContextCoordinator>,
    tools: Arc<ToolRegistry>,
    ledger: crate::harness::ledger::AttemptLedger,
    model: M,
    others: Vec<Arc<dyn crate::harness::HarnessDriver>>,
) -> Arc<crate::runtime::chat_runtime::SessionRuntime>
where
    M: miumiu_contracts::model::ModelClient + Clone + 'static,
{
    let rounds: Arc<dyn crate::harness::round::Rounds> = work.clone();
    sessions_bound(f, work, context, tools, ledger, model, others, rounds).await
}
/// `sessions_over` whose harness asks `rounds` about its rounds, not `work`.
/// The harness holds it weakly: the caller keeps it alive.
#[allow(clippy::too_many_arguments)]
async fn sessions_bound<M>(
    f: &Fixture,
    work: &Arc<WorkRuntime>,
    context: Arc<ContextCoordinator>,
    tools: Arc<ToolRegistry>,
    ledger: crate::harness::ledger::AttemptLedger,
    model: M,
    others: Vec<Arc<dyn crate::harness::HarnessDriver>>,
    rounds: Arc<dyn crate::harness::round::Rounds>,
) -> Arc<crate::runtime::chat_runtime::SessionRuntime>
where
    M: miumiu_contracts::model::ModelClient + Clone + 'static,
{
    let router = router(model);
    let prompts = Arc::new(crate::agent::prompt::PromptRuntime::new());
    let builder = Arc::new(crate::agent::factory::AgentFactory::new(router.clone(), tools.clone(), prompts.clone(), Arc::new(crate::features::standard_snapshot()), Default::default(), work.sandbox().clone()));
    let builtin = crate::harness::BuiltinDriver::new(ledger.clone(), router.clone(), &crate::features::standard_snapshot());
    let drivers = crate::harness::Drivers::new(Arc::new(builtin), others).unwrap();
    let harness = crate::harness::AttemptCoordinator::new(f.runtime.clone(), ledger, drivers, f.dir.path().to_owned(), &crate::features::standard_snapshot(), false, miumiu_contracts::permission::RuntimeMode::FullAccess, String::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    harness.configure(router, tools, crate::features::standard_snapshot(), false);
    harness.restore(&context, Some(rounds)).await.unwrap();
    let topics = crate::runtime::topic::TopicRegistry::new(f.runtime.shared_state());
    let topic_router = crate::runtime::topic::TopicRouter::new(topics.clone(), None);
    let sessions = crate::runtime::chat_runtime::SessionRuntime::new(
        builder,
        crate::runtime::chat_runtime::SessionRuntimeDependencies { harness, store: f.runtime.clone(), context, topics, topic_router, run_engine: runs, prompts, metrics: Arc::new(crate::runtime::metrics::Metrics::new()) },
        4,
    );
    // A delegated step's agent call runs through these sessions, as the
    // composition root binds it.
    if let Some(services) = work.graph_services.get() {
        services.calls.bind(&sessions);
    }
    sessions
}

#[test]
fn reservation_claim_races_and_foreign_store_rejection() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let (wid, rev, op, action) = reservation(&f, id);
    let runs = RunEngine::new(f.runtime.clone());
    let input = f.work.reserve_execution(&runs, wid, rev, op, action.clone()).unwrap();
    assert_eq!(input, f.work.reserve_execution(&runs, wid, rev, op, action.clone()).unwrap());
    assert_eq!(runs.get_run(&input.run.run_id).unwrap().unwrap().kind, RunKind::Work);
    assert!(matches!(f.work.reserve_execution(&runs, wid, rev + 1, op, action), Err(WorkError::IdempotencyConflict)));
    let barrier = Arc::new(Barrier::new(3));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let (work, rt, inp, b) = (f.work.clone(), f.runtime.clone(), input.clone(), barrier.clone());
            std::thread::spawn(move || { b.wait(); work.claim_execution(&RunEngine::new(rt), &ToolRegistry::new(), inp, vec![], None).unwrap() })
        })
        .collect();
    barrier.wait();
    let starts: Vec<_> = threads.into_iter().filter_map(|t| t.join().unwrap()).collect();
    assert_eq!((starts.len(), f.view(id).usage.open_segments), (1, 1));
    drop(starts);

    let id2 = create(&f, WorkBudget::default());
    let (cid, crev, cop, caction) = reservation(&f, id2);
    let before = f.view(id2);
    let other = tempfile::tempdir().unwrap();
    let other_rt = Arc::new(RuntimeStore::open(other.path()).unwrap());
    assert!(f.work.reserve_execution(&RunEngine::new(other_rt), cid, crev, cop, caction).is_err());
    assert_eq!((f.view(id2).revision, f.view(id2).active_run.is_none()), (before.revision, true));
}

#[tokio::test]
async fn input_notice_recovers_lost_ack_and_uncertain_grants_cannot_start_model() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let input = reserve(&f, id);
    let registry = ToolRegistry::new();
    let start = claim(&f, &registry, input.clone(), vec![]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let turn = crate::runtime::conversation::ConversationTurnRecord::for_execution(&input).unwrap();
    f.work.store.fail_commit_ack.store(true, Ordering::SeqCst);
    assert!(context.begin_execution(&input, &start.scope.handle(), turn, None).await.is_err());
    start.scope.handle().inputs_delivered(f.work.store.require::<ExecutionRound>(&super::super::store::round_key(id, &input.run.run_id)).unwrap().history.unwrap()).await.unwrap();
    let history = context.history(&input.run.session_id, 0, 10).await.unwrap();
    assert_eq!(history.entries[0].history.as_ref().unwrap().kind, HistoryKind::Notice);
    let worker_user = UserAuthority::from_local_input(history.entries[0].pin.clone(), crate::features::standard_snapshot());
    assert!(matches!(f.command_as(id, &worker_user, WorkUserAction::Pause), Err(WorkError::Unauthorized)));
    assert_eq!(f.inputs(id)[0].status, InputStatus::Pending);
    assert_eq!(context.restore_window(&input.run.session_id).await.unwrap().len(), 1);
    assert!(matches!(context.conversation(&input.run.session_id).await.unwrap()[0].items[0].content, crate::runtime::conversation::ConversationItemContent::Notice { .. }));
    assert!(f.runtime.ensure_chat_session(&input.run.session_id, "chat").await.is_err());
    assert!(f.runtime.clear_chat_session_data(&input.run.session_id).await.is_err());
    assert!(f.runtime.commit_session_undo(&input.run.session_id, &input.run.run_id).await.is_err());
    start.scope.handle().finish_active(12).await.unwrap();
    drop((start, context));
    let f = f.reopen();
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    assert_eq!(context.restore_window(&input.run.session_id).await.unwrap().len(), 1);
    assert_eq!((f.view(id).usage.active_ms, f.view(id).usage.finished_segments.get(&input.run.run_id).copied()), (12, Some(12)));

    let u_id = create(&f, WorkBudget::default());
    let (cid, crev, cop, caction) = reservation(&f, u_id);
    let run_id = match &caction { InternalAction::ReserveRound { run_id, .. } => run_id.clone(), _ => unreachable!() };
    let runs = RunEngine::new(f.runtime.clone());
    f.work.store.fail_commit_ack.store(true, Ordering::SeqCst);
    assert!(matches!(f.work.reserve_execution(&runs, cid, crev, cop, caction.clone()), Err(WorkError::CommitUnknown { .. })));
    let visible = runs.reserved_input(&run_id).unwrap();
    assert!(f.work.claim_execution(&runs, &registry, visible, vec![], None).is_err());
    let input = f.work.reserve_execution(&runs, cid, crev, cop, caction).unwrap();
    let mut changed = input.clone();
    changed.control_revision += 1;
    assert!(f.work.claim_execution(&runs, &registry, changed, vec![], None).is_err());
    let mut unsafe_tool = read_tool("read", Arc::new(Count(Arc::new(AtomicUsize::new(0)))));
    unsafe_tool.effect = ToolEffectContract::default();
    assert!(f.work.claim_execution(&runs, &registry, input, vec![ExecutionTool { operation: None, tool: unsafe_tool, commands: None }], None).is_err());
    let start = claim(&f, &registry, reserve(&f, create(&f, WorkBudget::default())), vec![]);
    let handle = start.scope.handle();
    assert!(handle.model_call(1, ModelCallKind::Task, 10, 100).await.is_err());
    let delivered = deliver(&f, &start).await;
    handle.model_call(1, ModelCallKind::Task, 10, 100).await.unwrap().settle(Some(TokenUsage { input_tokens: 10, output_tokens: 1, total_tokens: 11, ..Default::default() })).await.unwrap();
    handle.finish_active(1).await.unwrap();
    drop(start);
    assert!(handle.model_call(2, ModelCallKind::Task, 10, 100).await.is_err());
    drop(delivered);
}

struct PauseThenNested { work: Arc<WorkRuntime>, user: UserAuthority, id: WorkId }
#[async_trait::async_trait]
impl ToolHandler for PauseThenNested {
    async fn execute(&self, input: &serde_json::Value, invocation: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        let state = self.work.store.work(self.id)?;
        command_work(&self.work, &self.user, self.id, state.revision, OperationId::new(), &WorkUserAction::Pause, None)?;
        let nested = invocation.tool_snapshot().unwrap().execute("read", input, invocation).await;
        Ok(json!({"nested_dispatched": nested.success}))
    }
}

#[tokio::test]
async fn snapshot_gates_nested_dispatch_and_context_grants() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let input = reserve(&f, id);
    let registry = ToolRegistry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let start = claim(&f, &registry, input.clone(), vec![ExecutionTool::read_only(read_tool("read", Arc::new(Count(calls.clone())))).unwrap()]);
    let delivered = deliver(&f, &start).await;
    let handle = start.scope.handle();
    let snapshot = registry.execution_snapshot(&handle);
    let invocation = ToolInvocationContext::new(handle.scope(), handle.features()).with_run(input.run.clone()).with_execution(Some(handle.clone()));
    assert!(snapshot.execute("read", &json!({}), &invocation).await.success);
    let forged = ToolInvocationContext::new(handle.scope(), handle.features()).with_run(serde_json::from_value(serde_json::to_value(&input.run).unwrap()).unwrap());
    assert!(!snapshot.execute("read", &json!({}), &forged).await.success);
    let permit = handle.model_call(1, ModelCallKind::Task, 5, 50).await.unwrap();
    f.command(id, WorkUserAction::Pause).unwrap();
    permit.settle(Some(TokenUsage { input_tokens: 5, output_tokens: 10, total_tokens: 15, ..Default::default() })).await.unwrap();
    assert!(handle.model_call(2, ModelCallKind::Checkpoint, 5, 50).await.is_err());
    assert!(!snapshot.execute("read", &json!({}), &invocation).await.success);
    assert_eq!((calls.load(Ordering::SeqCst), f.view(id).usage.total_tokens), (1, 15));
    handle.finish_active(3).await.unwrap();
    start.scope.revoke();
    assert!(!snapshot.execute("read", &json!({}), &invocation).await.success);
    drop(delivered);

    let nid = create(&f, WorkBudget::default());
    let n_in = reserve(&f, nid);
    let ctx2 = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let reg2 = ToolRegistry::new();
    let tools = vec![
        ExecutionTool::read_only(read_tool("read", Arc::new(Count(reads.clone())))).unwrap(),
        ExecutionTool::read_only(read_tool("nested", Arc::new(PauseThenNested { work: f.work.clone(), user: f.user("pause nested"), id: nid }))).unwrap(),
        ExecutionTool::context(ctx2.tool(), BTreeSet::from(["inspect".into()])).unwrap(),
    ];
    let nstart = claim(&f, &reg2, n_in.clone(), tools);
    let _ndelivered = deliver(&f, &nstart).await;
    let nh = nstart.scope.handle();
    let nsnap = reg2.execution_snapshot(&nh);
    let ninv = ToolInvocationContext::new(nh.scope(), nh.features()).with_run(n_in.run.clone()).with_execution(Some(nh.clone()));
    assert_eq!(nsnap.get("context").unwrap().input_schema["properties"]["request"]["anyOf"].as_array().unwrap().len(), 1);
    // A command grant keeps the tool to Work's own records; a plain read keeps its own class.
    assert_eq!((nsnap.get("context").unwrap().effect.approval, nsnap.get("read").unwrap().effect.approval), (ApprovalClass::Internal, ApprovalClass::Command));
    assert_eq!(nsnap.execute("context", &json!({"request":{"command":"save_note","text":"nope"}}), &ninv).await.outcome, ToolOutcome::RejectedBeforeDispatch);
    let nested = nsnap.execute("nested", &json!({}), &ninv).await;
    assert!(nested.success && nested.output["nested_dispatched"] == false && reads.load(Ordering::SeqCst) == 0);
    let dispatched = crate::tools::dispatch::dispatch_tool_call(crate::tools::dispatch::ToolCallDispatch {
        snapshot: &nsnap,
        tool: &nsnap.get("read").unwrap(),
        call_id: "c1".into(),
        args: "{}".into(),
        abort: None,
        control: None,
        run_context: Some(n_in.run),
        events: None,
        context: None,
        result_gate: None,
    }).await.unwrap();
    assert!(dispatched.contains("error") && reads.load(Ordering::SeqCst) == 0);
    nh.finish_active(1).await.unwrap();
}

#[tokio::test]
async fn usage_budgets_uncertain_reopen_and_cumulative_defaults() {
    {
        let f = Fixture::new();
        let u_id = create(&f, WorkBudget::default());
        let ustart = claim(&f, &ToolRegistry::new(), reserve(&f, u_id), vec![]);
        let _udel = deliver(&f, &ustart).await;
        let uh = ustart.scope.handle();
        uh.model_call(1, ModelCallKind::Task, 10, 20).await.unwrap().settle(None).await.unwrap();
        uh.model_call(2, ModelCallKind::Checkpoint, 10, 20).await.unwrap().settle(Some(TokenUsage { input_tokens: 10, output_tokens: 2, total_tokens: 12, ..Default::default() })).await.unwrap();
        assert_eq!((f.view(u_id).usage.model_calls, f.view(u_id).usage.unsettled_calls), (2, 1));
        // A call that was never sent is withdrawn: no cost, no call, no uncertainty.
        let before = f.view(u_id).usage;
        uh.model_call(3, ModelCallKind::Task, 10, 20).await.unwrap().release().await.unwrap();
        let after = f.view(u_id).usage;
        assert_eq!(
            (after.model_calls, after.unsettled_calls, after.reserved_tokens, after.calls.len()),
            (before.model_calls, before.unsettled_calls, before.reserved_tokens, before.calls.len())
        );
        uh.finish_active(7).await.unwrap();
    }

    let mut f = Fixture::new();
    let mid = create(&f, WorkBudget { max_tokens: Some(10_000), max_active_ms: Some(10_000), ..Default::default() });
    let minp = reserve(&f, mid);
    let mstart = claim(&f, &ToolRegistry::new(), minp.clone(), vec![]);
    let mdel = deliver(&f, &mstart).await;
    let mh = mstart.scope.handle();
    mh.model_call(1, ModelCallKind::Task, 10, 100).await.unwrap().settle(None).await.unwrap();
    assert!(mh.model_call(2, ModelCallKind::Task, 10, 100).await.is_err());
    assert_eq!(f.view(mid).usage.unsettled_calls, 1);
    f.internal(mid, InternalAction::FinishRound { binding: minp.run.work.unwrap(), run_id: minp.run.run_id, outcome: RoundOutcome::Interrupted }).unwrap();
    drop((mh, mstart, mdel));
    f = f.reopen();
    f.command(mid, WorkUserAction::Retry).unwrap();
    let mview = f.view(mid);
    assert!(mview.recovery.contains(&RecoveryReason::UsageUncertain) && mview.usage.open_segments == 1 && mview.usage.reserved_tokens == 110 && mview.usage.calls.len() == 1);
    let (rid, rrev, rop, ract) = reservation(&f, mid);
    assert!(matches!(f.work.reserve_execution(&RunEngine::new(f.runtime.clone()), rid, rrev, rop, ract), Err(WorkError::UsageUncertain)));

    let sandbox = crate::tools::sandbox::Sandbox::new(f.dir.path().to_owned(), Default::default()).unwrap();
    f.work = WorkRuntime::with_options(
        f.runtime.clone(), f.db.clone(), "local-user",
        WorkBudget { max_model_calls: Some(2), max_tokens: Some(99_999), max_active_ms: Some(30_000) },
        sandbox, f.dir.path().join(".test-work-environments"), None,
    ).unwrap();
    let cid = create(&f, WorkBudget { max_tokens: Some(12_345), ..Default::default() });
    assert_eq!(f.view(cid).spec.definition.mandate.budget, WorkBudget { max_model_calls: Some(2), max_tokens: Some(12_345), max_active_ms: Some(30_000) });
    let mut prev_bind = None;
    for cycle in 1..=2 {
        let inp = reserve(&f, cid);
        if let Some(p) = prev_bind { assert_ne!(inp.run.work.unwrap().assignment_id, p); }
        prev_bind = Some(inp.run.work.unwrap().assignment_id);
        let mut st = claim(&f, &ToolRegistry::new(), inp.clone(), vec![]);
        let ctx = deliver(&f, &st).await;
        let h = st.scope.handle();
        h.model_call(1, ModelCallKind::Task, 10, 100).await.unwrap().settle(Some(TokenUsage { input_tokens: 10, output_tokens: 30, total_tokens: 40, ..Default::default() })).await.unwrap();
        let round = Round { binding: inp.run.work.unwrap(), id: inp.run.run_id, inputs: inp.inputs.iter().map(|i| i.input_id).collect() };
        f.propose(&round, f.report(&round, ReportNext::Deliver, vec![])).unwrap();
        assert!(h.model_call(2, ModelCallKind::Task, 10, 100).await.is_err());
        st.run.complete().await.unwrap();
        h.finish_active(5).await.unwrap();
        f.finish(&round, RoundOutcome::Succeeded).unwrap();
        assert_eq!((f.view(cid).phase, f.view(cid).usage.model_calls), (WorkPhase::Completed, cycle));
        let mut user = f.user("continue");
        user.features = crate::features::standard_snapshot();
        f.command_as(cid, &user, WorkUserAction::Reopen { spec: None }).unwrap();
        assert_eq!(f.view(cid).cycle_no, cycle + 1);
        drop(ctx);
    }
    assert_eq!((f.view(cid).usage.total_tokens, f.view(cid).usage.active_ms), (80, 10));
    let (rid, rrev, rop, ract) = reservation(&f, cid);
    assert!(matches!(f.work.reserve_execution(&RunEngine::new(f.runtime.clone()), rid, rrev, rop, ract), Err(WorkError::BudgetExhausted)));
}

#[tokio::test]
async fn session_worker_checkpoint_budget_and_exclusive_session_owner() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let f = Fixture::new();
    let id = create(&f, WorkBudget { max_model_calls: Some(2), ..Default::default() });
    let input = reserve(&f, id);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::text(r#"{"goal":"research originals","constraints":[],"progress":[],"next_step":"read sources"}"#), MockStreamEvent::final_response_with_total_tokens(100)],
        vec![MockStreamEvent::text("research result for review"), MockStreamEvent::final_response_with_total_tokens(80)],
        vec![MockStreamEvent::text("ordinary chat reply"), MockStreamEvent::final_response_with_total_tokens(25)],
    ]);
    let tools = Arc::new(ToolRegistry::new());
    let start = claim(&f, &tools, input.clone(), vec![]);
    context.begin_execution(&input, &start.scope.handle(), crate::runtime::conversation::ConversationTurnRecord::for_execution(&input).unwrap(), None).await.unwrap();
    assert!(context.request_compaction(&input.run.session_id).await.unwrap());
    let work = f.work_runtime();
    let sessions = sessions(&f, &work, context.clone(), tools, ledger(&f), model.clone()).await;
    assert!(sessions.try_create_session(&input.run.session_id).await.is_err());
    sessions.run_work(start).await.unwrap();
    assert_eq!((model.request_count(), f.view(id).usage.model_calls, f.view(id).usage.total_tokens, f.view(id).usage.open_segments), (2, 2, 180, 0));
    assert!(model.requests().iter().all(|r| r.max_tokens.is_some()) && f.view(id).outcome.is_none());
    let stored = RunEngine::new(f.runtime.clone()).get_run(&input.run.run_id).unwrap().unwrap();
    assert_eq!((stored.kind, stored.status), (RunKind::Work, crate::runtime::run::RunStatus::Completed));
    f.internal(id, InternalAction::FinishRound { binding: input.run.work.unwrap(), run_id: input.run.run_id.clone(), outcome: RoundOutcome::Succeeded }).unwrap();
    assert!(f.view(id).recovery.contains(&RecoveryReason::MissingReport));
    f.command(id, WorkUserAction::Retry).unwrap();
    let (rid, rrev, rop, raction) = reservation(&f, id);
    assert!(matches!(f.work.reserve_execution(&RunEngine::new(f.runtime.clone()), rid, rrev, rop, raction), Err(WorkError::BudgetExhausted)));
    let projected = context.conversation(&input.run.session_id).await.unwrap();
    assert!(projected.len() == 1 && projected[0].run_kind == RunKind::Work && matches!(projected[0].items[0].content, crate::runtime::conversation::ConversationItemContent::Notice { .. }));
    assert!(serde_json::to_string(&context.restore_window(&input.run.session_id).await.unwrap()).unwrap().contains("research result for review"));

    let normal = sessions.try_create_session("normal").await.unwrap();
    assert!(
        normal.feature_snapshot().contains_feature_id(crate::features::WORKSPACE_READ)
            && normal
                .agent
                .prompt_turn(crate::agent::core::TurnInput {
                    canonical_parts: vec![crate::llm::types::ChatContentPart::text("forged work run")],
                    run_context: Some(input.run),
                    ..Default::default()
                })
                .await
                .is_err()
    );
    normal.run_test_turn("ordinary chat input").await.unwrap();
    assert_eq!((model.request_count(), f.view(id).usage.model_calls), (3, 2));
    let chat = context.conversation("normal").await.unwrap();
    assert!(chat[0].run_kind == RunKind::Chat && matches!(chat[0].items[0].content, crate::runtime::conversation::ConversationItemContent::UserMessage { .. }));

    let race_id = create(&f, WorkBudget::default());
    let (cid, crev, cop, caction) = reservation(&f, race_id);
    let session = format!("worker-{race_id}");
    let barrier = Arc::new(Barrier::new(3));
    let chat_t = {
        let (rt, s, b) = (f.runtime.clone(), session.clone(), barrier.clone());
        std::thread::spawn(move || { b.wait(); rt.claim_chat_session(&s).is_ok() })
    };
    let work_t = {
        let (w, rt, b) = (f.work.clone(), f.runtime.clone(), barrier.clone());
        std::thread::spawn(move || { b.wait(); w.reserve_execution(&RunEngine::new(rt), cid, crev, cop, caction).is_ok() })
    };
    barrier.wait();
    let (chat_won, work_won) = (chat_t.join().unwrap(), work_t.join().unwrap());
    assert_ne!(chat_won, work_won);
    assert_eq!((f.runtime.work_session_owner(&session).unwrap(), f.view(race_id).active_run.is_some()), (work_won.then_some(race_id), work_won));
}

/// A write whose connection drops after it was sent: the effect may have landed.
struct LostWrite;
#[async_trait::async_trait]
impl ToolHandler for LostWrite {
    async fn execute(&self, _: &serde_json::Value, _: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("connection lost after the write was sent")
    }
}

/// A Work grant declares what asking before each tool's effect would be
/// about from the same operation that gives the tool its role. A coding
/// Work's project tools are classed in its integration test.
#[tokio::test]
async fn a_work_grant_classes_each_tool_for_approval_with_its_role() {
    use ApprovalClass::*;
    use ExecutionOperation::*;
    use WorkToolRole::*;
    let f = Fixture::new();
    let mut user = f.user("class the grant");
    user.features = crate::features::standard_snapshot();
    let mut spec = f.spec(&user, CompletionPolicy::OnDelivery);
    spec.mandate.orchestration.extend(
        [WorkOrchestration::Graph, WorkOrchestration::Delegate]
            .into_iter()
            .filter(|mode| crate::work::model::orchestration_compiled(*mode)),
    );
    let input = reserve(&f, create_work(&f.work, &user, OperationId::new(), spec, None).unwrap().work_id);
    let tool = |name: &str, feature: &str| {
        let mut tool = read_tool(name, Arc::new(Count(Arc::default())));
        tool.feature = crate::features::FeatureId::new(feature).unwrap();
        tool.effect = ToolEffectContract::non_idempotent_write();
        tool
    };
    let work = crate::features::ORCHESTRATION_WORK;
    let grants = [
        #[cfg(feature = "feature-work-graph")]
        ("run_graph", Graph, WorkOrchestration::Graph.feature(), ChildExecution, Child),
        #[cfg(feature = "feature-delegate")]
        ("hand_out", ExecutionOperation::Delegate, WorkOrchestration::Delegate.feature(), ChildExecution, Child),
        ("report", Report, work, Local, Internal),
    ];
    let registry = ToolRegistry::new();
    let start = claim(&f, &registry, input, grants.iter().map(|(name, op, feature, ..)| ExecutionTool::work(tool(name, feature), *op)).collect());
    let snapshot = registry.execution_snapshot(&start.scope.handle());
    for (name, _, _, role, class) in grants {
        let effect = snapshot.get(name).unwrap().effect;
        assert_eq!((effect.work_role, effect.approval), (Some(role), class), "{name}");
    }
}

/// An operator's reconciliation of a round's attempt goes through the
/// coordinator's live control path: the harness hands the decided attempt to
/// Work through the `Rounds` port bound in `restore`, which settles the round
/// and acknowledges the projection, and only then does the worker turn close.
#[tokio::test]
async fn reconciling_a_round_attempt_settles_the_round_and_ends_its_turn() {
    use crate::harness::ledger::{AttemptPhase, ControlAction, ControlCommand, ControlStatus};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use mmdb::context::TurnState;
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let input = reserve(&f, id);
    let (session, run_id) = (input.run.session_id.clone(), input.run.run_id.clone());
    let mut write = read_tool("save_draft", Arc::new(LostWrite));
    write.feature = crate::features::FeatureId::new(crate::features::ORCHESTRATION_WORK).unwrap();
    write.effect = ToolEffectContract::idempotent_write();
    let tools = Arc::new(ToolRegistry::new());
    let start = claim(&f, &tools, input.clone(), vec![ExecutionTool::work(write, ExecutionOperation::SaveArtifact)]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let model = MockModel::from_stream_turns([vec![
        MockStreamEvent::tool_call("save", "save_draft", json!({})),
        MockStreamEvent::final_response_with_total_tokens(10),
    ]]);
    let work = f.work_runtime();
    let ledger = ledger(&f);
    let sessions = sessions(&f, &work, context.clone(), tools, ledger.clone(), model).await;
    // The write's effect is unknown, so the round's attempt awaits reconciliation
    // and the round and its turn stay open.
    let _ = sessions.run_work(start).await;
    let attempt = ledger.current(&run_id).unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::NeedsReconciliation);
    assert_eq!(f.view(id).active_run.as_deref(), Some(run_id.as_str()));
    assert!(matches!(context.turn_state(&session, &run_id).await.unwrap(), Some(TurnState::Open(_))));

    let receipt = sessions
        .harness()
        .control(&attempt.key, &ControlCommand {
            command_id: "reconcile-lost-write".into(),
            control_revision: attempt.control_revision,
            action: ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "the draft was not saved".into(), actor: "owner".into() },
        })
        .await
        .unwrap();
    assert_eq!(receipt.status, ControlStatus::Accepted);
    let round: ExecutionRound = f.work.store.require(&super::super::store::round_key(id, &run_id)).unwrap();
    assert!(matches!(round.status, RoundStatus::Settled { outcome: RoundOutcome::Failed, .. }), "{:?}", round.status);
    assert!(f.view(id).active_run.is_none());
    assert!(ledger.pending_projections().unwrap().iter().all(|p| p.key != attempt.key));
    assert!(matches!(context.turn_state(&session, &run_id).await.unwrap(), Some(TurnState::Closed(_))));
}

/// A round's meter that reads what the test last set, bound in place of
/// Work's own: a live round asks its `Rounds` for nothing else.
struct ScriptedMeter(std::sync::Mutex<crate::harness::round::RoundMeter>);
#[async_trait::async_trait]
impl crate::harness::round::Rounds for ScriptedMeter {
    fn meter(&self, _: WorkBinding, _: &WorkBudget) -> anyhow::Result<crate::harness::round::RoundMeter> {
        Ok(*self.0.lock().unwrap())
    }
    fn reopen(self: Arc<Self>, _: &crate::harness::ledger::AttemptRecord) -> anyhow::Result<Arc<dyn crate::harness::round::RoundOwner>> {
        anyhow::bail!("this test restarts nothing")
    }
    async fn reconcile(&self, _: &crate::harness::ledger::AttemptLedger, _: &crate::harness::ledger::AttemptRecord) -> anyhow::Result<()> {
        anyhow::bail!("this test reconciles nothing")
    }
}
/// A read that tells the test it started, then waits until the test lets it
/// finish: its round's attempt stays running with no model call in flight.
struct Parked {
    reached: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl ToolHandler for Parked {
    async fn execute(&self, _: &serde_json::Value, _: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        self.reached.notify_one();
        self.release.notified().await;
        Ok(json!({"read": true}))
    }
}

/// When the owner hands a round's attempt to another profile, the successor
/// starts from what the round spent since the reading dispatch fixed: per
/// count, the larger of the ledger's own and the round meter's delta, with
/// tokens unknown while one of the round's calls is in flight. The reading at
/// the handoff becomes the successor's baseline. While the round's budget is
/// spent or unresolved the handoff is refused.
#[tokio::test]
async fn a_round_attempt_hands_off_what_its_round_spent_since_dispatch() {
    use crate::harness::{
        ledger::{AttemptRecord, ControlAction, ControlCommand, ControlStatus, Spend},
        round::RoundMeter,
    };
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let f = Fixture::new();
    let id = create(&f, WorkBudget::default());
    let input = reserve(&f, id);
    let run_id = input.run.run_id.clone();
    let (reached, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
    let parked = read_tool("wait_for_owner", Arc::new(Parked { reached: reached.clone(), release: release.clone() }));
    let tools = Arc::new(ToolRegistry::new());
    let start = claim(&f, &tools, input.clone(), vec![ExecutionTool::read_only(parked).unwrap()]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("park", "wait_for_owner", json!({})), MockStreamEvent::final_response_with_total_tokens(10)],
        vec![MockStreamEvent::tool_call("park-again", "wait_for_owner", json!({})), MockStreamEvent::final_response_with_total_tokens(20)],
        vec![MockStreamEvent::text("taken over"), MockStreamEvent::final_response_with_total_tokens(30)],
    ]);
    let reading = |calls, tokens, in_flight, exhausted| RoundMeter { settled: Spend { calls: Some(calls), tokens: Some(tokens) }, in_flight, exhausted };
    let meter = Arc::new(ScriptedMeter(std::sync::Mutex::new(reading(2, 100, false, false))));
    let work = f.work_runtime();
    let ledger = ledger(&f);
    let sessions = sessions_bound(&f, &work, context, tools, ledger.clone(), model, Vec::new(), meter.clone()).await;
    sessions.harness().save_profile(serde_json::from_value(json!({"id": "second", "revision": 0})).unwrap()).unwrap();
    // Hands the parked attempt to `profile` once the meter reads `now`.
    let hand_off = |command: &'static str, profile: &'static str, now: RoundMeter| {
        let (ledger, run_id, meter, sessions) = (&ledger, &run_id, &meter, &sessions);
        async move {
            let parked = ledger.current(run_id).unwrap().unwrap();
            *meter.0.lock().unwrap() = now;
            let action = ControlAction::Handoff { profile_id: profile.into(), reason: "the owner moved the round".into() };
            let command = ControlCommand { command_id: command.into(), control_revision: parked.control_revision, action };
            (parked.clone(), sessions.harness().control(&parked.key, &command).await.unwrap().status)
        }
    };
    let owner = async {
        reached.notified().await;
        let (first, refused) = hand_off("while-spent", "second", reading(2, 400, false, true)).await;
        let (_, moved) = hand_off("hand-over", "second", reading(2, 400, false, false)).await;
        release.notify_one();
        reached.notified().await;
        let (second, moved_back) = hand_off("hand-back", "builtin", reading(3, 450, true, false)).await;
        release.notify_one();
        assert_eq!((refused, moved, moved_back), (ControlStatus::Blocked, ControlStatus::Accepted, ControlStatus::Accepted));
        (first, second)
    };
    let both = async { tokio::join!(Box::pin(sessions.run_work(start)), owner) };
    let (ran, (first, second)) = tokio::time::timeout(std::time::Duration::from_secs(30), both)
        .await
        .expect("each handoff stops the parked attempt");
    ran.unwrap();

    let prior = |a: &AttemptRecord| (a.scope.prior.calls, a.scope.prior.tokens);
    let baseline = |a: &AttemptRecord| a.scope.owner_meter_at_dispatch.map(|m| (m.calls, m.tokens));
    // Dispatch fixed the meter's reading at the time as the first attempt's baseline.
    assert_eq!((prior(&first), baseline(&first)), ((Some(0), Some(0)), Some((Some(2), Some(100)))));
    // The first made one call of 10 tokens; the meter adds no call but 300 tokens.
    assert_eq!((second.key.fence, second.decision.selected.as_deref(), second.previous.as_ref()), (2, Some("second"), Some(&first.key)));
    assert_eq!((prior(&second), baseline(&second)), ((Some(1), Some(300)), Some((Some(2), Some(400)))));
    // The second made one call of 20 tokens, as many calls as the meter adds,
    // but a call of the round is in flight: what its tokens add is unknown.
    let last = ledger.current(&run_id).unwrap().unwrap();
    assert_eq!((last.key.fence, last.decision.selected.as_deref(), last.previous.as_ref()), (3, Some("builtin"), Some(&second.key)));
    assert_eq!((prior(&last), baseline(&last)), ((Some(2), None), Some((Some(3), Some(450)))));
}

#[tokio::test]
async fn child_lease_shares_limits_and_revocation() {
    let f = Fixture::new();
    let id = create(&f, WorkBudget { max_model_calls: Some(1), max_tokens: Some(500), ..Default::default() });
    let reg = ToolRegistry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let start = claim(&f, &reg, reserve(&f, id), vec![
        ExecutionTool::source(read_tool("project_read", Arc::new(Count(calls.clone())))).unwrap(),
        ExecutionTool::read_only(read_tool("work_report", Arc::new(Count(calls.clone())))).unwrap(),
    ]);
    let _ctx = deliver(&f, &start).await;
    let root = start.scope.handle();
    for denied in ["shell", "project_write", "work_report", "action_bound_write"] {
        assert!(root.child("other", &BTreeSet::from([denied.to_string()])).is_err());
    }
    let child = root.child("bounded-child", &BTreeSet::from(["project_read".to_string()])).unwrap();
    assert!(child.child("recursive", &BTreeSet::new()).is_err());
    let tools = reg.execution_snapshot(&child);
    assert_eq!(tools.list_tools().len(), 1);
    let call = ToolInvocationContext::new(child.scope(), child.features()).with_run(child.run().clone()).with_execution(Some(child.clone()));
    assert!(tools.execute("project_read", &json!({}), &call).await.success);
    for denied in ["action_bound_write", "project_write", "shell"] {
        assert_eq!(tools.execute(denied, &json!({}), &call).await.outcome, ToolOutcome::RejectedBeforeDispatch);
    }
    child.model_call(1, ModelCallKind::Delegate, 10, 20).await.unwrap().settle(None).await.unwrap();
    assert!(root.child("new-child", &BTreeSet::new()).unwrap().model_call(1, ModelCallKind::Planner, 10, 20).await.is_err());
    assert!(root.model_call(2, ModelCallKind::Task, 10, 20).await.is_err());
    assert_eq!((f.view(id).usage.model_calls, f.view(id).usage.unsettled_calls), (1, 1));
    f.command(id, WorkUserAction::Pause).unwrap();
    assert!(!tools.execute("project_read", &json!({}), &call).await.success && calls.load(Ordering::SeqCst) == 1);
}

/// A round that calls Work's `delegate` tool runs the task as a child graph
/// whose one agent node is a child call of the round's attempt: the call
/// runs in a child session under the Work session, keyed by the node's
/// execution, which names it; it runs within the round's mode and beside
/// its lease, its task sourced from the round's guard sources, under
/// Work's delegation instructions. Its model call goes through the Work's
/// lease, so the Work counts it. The graph's owner records the round
/// attempt that drives it, and the round gets the child's answer back.
#[cfg(feature = "feature-delegate")]
#[tokio::test]
async fn a_round_delegates_a_task_through_a_child_graph() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::graph::{model::{GraphRunStatus, RoundAttempt}, GraphStore};
    let mut f = Fixture::new();
    // Work offers its orchestration tools only on a host that grants them.
    let sandbox = crate::tools::sandbox::Sandbox::new(f.dir.path().to_owned(), Default::default()).unwrap();
    f.work = WorkRuntime::with_options(
        f.runtime.clone(), f.db.clone(), "local-user", WorkBudget::default(),
        sandbox, f.dir.path().join(".test-work-environments"), Some(crate::features::standard_snapshot()),
    ).unwrap();
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("hand-off", "delegate", json!({"request": {"task": "summarize the supplied sources", "tools": []}})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("delegated answer"), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("the child summarized the sources"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let work = f.work_runtime();
    work.install_graph_services(router(model.clone()), Default::default());
    let mut user = f.user("delegate one task");
    user.features = crate::features::standard_snapshot();
    let mut spec = f.spec(&user, CompletionPolicy::OnDelivery);
    spec.mandate.orchestration.insert(WorkOrchestration::Delegate);
    let id = create_work(&f.work, &user, OperationId::new(), spec, None).unwrap().work_id;
    let input = reserve(&f, id);
    let grants = crate::work::tools::assemble(&work, &input, &f.view(id).spec.definition).unwrap();
    assert!(grants.iter().any(|g| g.tool.name == "delegate"));
    let start = claim(&f, &registry, input.clone(), grants);
    let ledger = ledger(&f);
    let sessions = sessions(&f, &work, context.clone(), registry, ledger.clone(), model.clone()).await;
    tokio::time::timeout(std::time::Duration::from_secs(30), sessions.run_work(start))
        .await
        .expect("the delegated child completes without a decision")
        .unwrap();

    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let delegated = requests
        .iter()
        .find(|r| r.system.as_deref().unwrap_or_default().contains("Complete this single delegated step with only the granted tools."))
        .expect("the child's model request carries Work's delegation instructions");
    assert!(serde_json::to_string(&delegated.messages).unwrap().contains("summarize the supplied sources"));
    let store = GraphStore::new(f.runtime.clone());
    let children = store.work_children(id, input.run.work.unwrap().cycle_no).unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].status, GraphRunStatus::Completed);
    let executions = store.list_node_executions(&children[0].run_id).unwrap();
    let execution = &executions.iter().find(|e| e.value.output == Some(json!({"text": "delegated answer"}))).expect("the node took the child's answer").value;
    let child = miumiu_contracts::harness::ChildCall::of(&children[0].run_id, &execution.execution_id);
    assert_eq!(execution.child, Some(child.clone()), "the execution names the call it made");

    let round = ledger.current(&input.run.run_id).unwrap().unwrap();
    let owner = children[0].work_owner.as_ref().unwrap();
    assert_eq!(owner.mode, WorkOrchestration::Delegate);
    assert_eq!(owner.round, RoundAttempt { attempt: round.key.clone(), mode: round.scope.mode }, "the owner records the round attempt that drove the graph");
    let attempt = ledger.current(&child.run).unwrap().expect("the child ran in its child run");
    assert_eq!(attempt.phase, crate::harness::ledger::AttemptPhase::Settled);
    assert_eq!((attempt.scope.parent.as_ref(), attempt.scope.mode.runtime), (Some(&round.key), round.scope.mode.runtime));
    assert_eq!(f.runtime.root_session(&child.session), input.run.session_id, "the owner answers it in the Work session");
    let task = context.history(&child.session, 0, 100).await.unwrap().entries.into_iter().next().expect("the child opened its turn");
    assert_eq!(task.sources, input.guard_sources());
    assert_eq!(f.view(id).usage.model_calls, 3, "the child's model call goes through the Work's lease");
    assert!(serde_json::to_string(&requests.last().unwrap().messages).unwrap().contains("delegated answer"));
}

/// A task too long for an agent node (over 32 KiB) is refused before its
/// graph is made: nothing ran, so the delegate call fails with no effect,
/// the model learns why, and the round settles rather than waiting for the
/// owner to say what the call did.
#[cfg(feature = "feature-delegate")]
#[tokio::test]
async fn a_round_delegating_a_task_too_long_for_a_node_is_refused_with_no_effect() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::graph::GraphStore;
    let mut f = Fixture::new();
    let sandbox = crate::tools::sandbox::Sandbox::new(f.dir.path().to_owned(), Default::default()).unwrap();
    f.work = WorkRuntime::with_options(
        f.runtime.clone(), f.db.clone(), "local-user", WorkBudget::default(),
        sandbox, f.dir.path().join(".test-work-environments"), Some(crate::features::standard_snapshot()),
    ).unwrap();
    let task = "a".repeat(crate::runtime::graph::validator::MAX_AGENT_PROMPT_BYTES + 1);
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("hand-off", "delegate", json!({"request": {"task": task, "tools": []}})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("the task was too long to delegate"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let work = f.work_runtime();
    work.install_graph_services(router(model.clone()), Default::default());
    let mut user = f.user("delegate one long task");
    user.features = crate::features::standard_snapshot();
    let mut spec = f.spec(&user, CompletionPolicy::OnDelivery);
    spec.mandate.orchestration.insert(WorkOrchestration::Delegate);
    let id = create_work(&f.work, &user, OperationId::new(), spec, None).unwrap().work_id;
    let input = reserve(&f, id);
    let grants = crate::work::tools::assemble(&work, &input, &f.view(id).spec.definition).unwrap();
    let start = claim(&f, &registry, input.clone(), grants);
    let ledger = ledger(&f);
    let sessions = sessions(&f, &work, context.clone(), registry, ledger.clone(), model.clone()).await;
    tokio::time::timeout(std::time::Duration::from_secs(30), sessions.run_work(start))
        .await
        .expect("the round ends")
        .unwrap();

    let store = GraphStore::new(f.runtime.clone());
    assert!(store.work_children(id, input.run.work.unwrap().cycle_no).unwrap().is_empty(), "no graph was made");
    let round = ledger.current(&input.run.run_id).unwrap().unwrap();
    assert_eq!(round.phase, crate::harness::ledger::AttemptPhase::Settled);
    let outcomes: Vec<_> = context.history(&input.run.session_id, 0, 100).await.unwrap().entries.into_iter()
        .filter_map(|h| match h.history.map(|e| e.kind) {
            Some(mmdb::context::HistoryKind::ToolResult { outcome, .. }) => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes, vec![mmdb::context::ToolOutcome::FailedNoEffect]);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(serde_json::to_string(&requests[1].messages).unwrap().contains("exceeds 32768 bytes"));
}

#[cfg(feature = "feature-work-graph")]
#[tokio::test]
async fn child_graph_creation_replay_and_plan_revision() {
    use crate::runtime::graph::{executor::*, model::*, planner::GraphPlannerError, GraphEngine, GraphPlanner, GraphRunRequest, GraphStore, InitialPlanRequest, ReplanRequest, ReplanResult};

    let f2 = Fixture::new();
    let mut user = f2.user("owned graph");
    user.features = crate::features::standard_snapshot();
    let mut spec = f2.spec(&user, CompletionPolicy::HumanReview);
    spec.mandate.orchestration.insert(WorkOrchestration::Graph);
    let gid = create_work(&f2.work, &user, OperationId::new(), spec, None).unwrap().work_id;
    let input = reserve(&f2, gid);
    let gstart = claim(&f2, &ToolRegistry::new(), input.clone(), vec![]);
    let _gctx = deliver(&f2, &gstart).await;
    let gchild = gstart.scope.handle().child("child-run", &BTreeSet::new()).unwrap();
    let owner = WorkGraphOwner {
        tool_roles: Some(Default::default()), binding: input.run.work.unwrap(), root_run_id: input.run.run_id.clone(),
        invocation_id: "call-a".into(), tools: BTreeSet::new(), mode: WorkOrchestration::Graph,
        spec_revision: input.spec_revision, control_revision: input.control_revision,
        environment_id: input.environment_id.clone(), request_digest: "initial".into(),
        round: round_attempt(&input.run.run_id),
    };
    struct NoDispatch;
    #[async_trait::async_trait]
    impl GraphNodeExecutor for NoDispatch {
        async fn execute(&self, _: NodeExecutionRequest) -> Result<NodeExecutionOutput, NodeExecutionFailure> { panic!("no dispatch") }
    }
    let store = GraphStore::new(f2.runtime.clone());
    let engine = GraphEngine::new(store.clone(), Arc::new(NoDispatch));
    let gdef = serde_json::from_value(json!({"graphId":"check","entryNodeId":"a","terminalNodeIds":["a"],"nodes":[{"nodeId":"a","kind":"approval","prompt":"approve?"}]})).unwrap();
    let mut greq = GraphRunRequest::new("worker", gdef, json!({}));
    greq.run_id = Some("child-run".into());
    let owned = engine.clone().with_work(owner.clone(), gchild.clone());
    assert_eq!(owned.create_run(greq.clone()).await.unwrap(), owned.create_run(greq.clone()).await.unwrap());
    assert_eq!((store.work_children(gid, 1).unwrap().len(), store.list_plans("child-run").unwrap().len()), (1, 1));
    let mut conflict = owner.clone();
    conflict.request_digest = "different".into();
    assert!(engine.clone().with_work(conflict, gchild).create_run(greq).await.is_err());
    let (calls_ledger, runs) = (ledger(&f2), crate::runtime::run::RunEngine::new(f2.runtime.clone()));
    let calls = crate::runtime::agent_call::CallRecords { ledger: &calls_ledger, runs: &runs };
    assert!(engine.resume("child-run").await.is_err() && engine.cancel("child-run").await.is_err() && engine.recover_incomplete(&calls).await.unwrap().resumable_run_ids.is_empty());

    struct Planner { inputs: std::sync::Mutex<Vec<PlannerContext>>, graph: GraphDefinition, replacement: GraphDefinition }
    #[async_trait::async_trait]
    impl GraphPlanner for Planner {
        async fn plan(&self, req: InitialPlanRequest) -> Result<GraphDefinition, GraphPlannerError> {
            assert_eq!(req.goal, req.context.goal);
            self.inputs.lock().unwrap().push(req.context);
            Ok(self.graph.clone())
        }
        async fn replan(&self, req: ReplanRequest) -> Result<ReplanResult, GraphPlannerError> {
            assert!(matches!(req.cause, ReplanCause::ExecutionFailure { .. }) && req.failed_execution.as_ref().unwrap().node_id == "bad" && req.completed_executions.iter().any(|e| e.node_id == "prefix"));
            self.inputs.lock().unwrap().push(req.context);
            Ok(ReplanResult { graph: self.replacement.clone(), explanation: "Replace failed".into() })
        }
    }
    struct Executor(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl GraphNodeExecutor for Executor {
        async fn execute(&self, req: NodeExecutionRequest) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
            self.0.lock().unwrap().push(req.node.node_id.clone());
            if req.node.node_id == "bad" { Err(NodeExecutionFailure::permanent("bad_input", "replan")) } else { Ok(NodeExecutionOutput { output: json!({"ok":true}), ..Default::default() }) }
        }
    }
    let f3 = Fixture::new();
    let mut u3 = f3.user("owned graph replan");
    u3.features = crate::features::standard_snapshot();
    let mut s3 = f3.spec(&u3, CompletionPolicy::HumanReview);
    s3.mandate.orchestration.insert(WorkOrchestration::Graph);
    let r_id = create_work(&f3.work, &u3, OperationId::new(), s3, None).unwrap().work_id;
    let r_input = reserve(&f3, r_id);
    let r_start = claim(&f3, &ToolRegistry::new(), r_input.clone(), vec![]);
    let r_ctx = deliver(&f3, &r_start).await;
    let rev_child = r_start.scope.handle().child("revision-child", &BTreeSet::new()).unwrap();
    let rev_owner = WorkGraphOwner {
        invocation_id: "review".into(), request_digest: "review".into(), binding: r_input.run.work.unwrap(), root_run_id: r_input.run.run_id.clone(),
        tool_roles: Some(Default::default()), tools: BTreeSet::new(), mode: WorkOrchestration::Graph,
        spec_revision: r_input.spec_revision, control_revision: r_input.control_revision, environment_id: r_input.environment_id.clone(),
        round: round_attempt(&r_input.run.run_id),
    };
    let graph = |leaf: &str| serde_json::from_value::<GraphDefinition>(json!({"graphId":"g","entryNodeId":"prefix","terminalNodeIds":[leaf],"nodes":[{"nodeId":"prefix","kind":"restrictedAgent","prompt":"check","effectClass":"pure","outputSchema":{"type":"object"}},{"nodeId":leaf,"kind":"restrictedAgent","prompt":"compare","effectClass":"pure","outputSchema":{"type":"object"}}],"edges":[{"edgeId":"next","fromNodeId":"prefix","toNodeId":leaf}]})).unwrap();
    let planner = Arc::new(Planner { inputs: Default::default(), graph: graph("bad"), replacement: graph("fixed") });
    let exec = Arc::new(Executor(Default::default()));
    let r_store = GraphStore::new(f3.runtime.clone());
    let pengine = GraphEngine::new(r_store.clone(), exec.clone()).with_work(rev_owner, rev_child).with_planner(planner.clone());
    let goal = "Compare the two supplied sources";
    let pins = r_input.sources();
    assert!(!pins.is_empty());
    let first = pengine.create_planned_work(goal.into(), pins.clone()).await.unwrap();
    let second = pengine.drive_work(&first.run_id).await.unwrap();
    assert_eq!((second.status, second.active_plan_revision), (GraphRunStatus::Completed, 2));
    assert_eq!(*exec.0.lock().unwrap(), vec!["prefix", "bad", "fixed"]);
    drop((pengine, r_store, r_start, r_ctx));
    let f3 = f3.reopen();
    let store = GraphStore::new(f3.runtime.clone());
    let durable = store.get_run(&second.run_id).unwrap().unwrap().value;
    let plans = store.list_plans(&durable.run_id).unwrap();
    assert!(durable.context.goal == goal && durable.context.references == pins && plans.len() == 2 && plans.iter().all(|p| p.value.context_refs == pins));
    assert!(planner.inputs.lock().unwrap().iter().all(|c| c.goal == goal && c.references == pins && c.records.is_empty()) && store.list_node_executions(&second.run_id).unwrap().len() == 3);
}

/// A chat session cannot expire while a Work it authorized is unfinished.
#[cfg(all(feature = "feature-work", feature = "feature-memory"))]
#[tokio::test]
async fn an_unfinished_work_keeps_the_session_that_authorized_it_from_expiring() {
    use crate::runtime::session_purge::{Expiry, SessionCopies, SessionEndGuard, SessionExpirer, SessionSweeper};
    use miumiu_contracts::session::PurgeBlocker;
    let f = Fixture::new();
    // Its creation message is in the chat session "front".
    let id = f.create(CompletionPolicy::OnDelivery);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let work = f.work_runtime();
    let model = crate::llm::providers::mock::MockModel::default();
    let ledger = ledger(&f);
    let sessions = sessions(&f, &work, context.clone(), Arc::new(ToolRegistry::new()), ledger.clone(), model).await;
    let copies = SessionCopies::new(
        f.runtime.clone(),
        ledger,
        crate::runtime::topic::TopicRegistry::new(f.runtime.shared_state()),
    );
    let guard = SessionEndGuard::new(context.clone(), f.runtime.clone(), Some(work.clone()));
    let events = crate::runtime::control_events::ControlEvents::new(f.runtime.clone());
    let expirer = SessionExpirer::new(guard, sessions, SessionSweeper::new(context.clone(), copies), events);

    let blocked = expirer.expire("front", None).await.unwrap();
    assert_eq!(blocked, Expiry::Blocked(vec![PurgeBlocker::Work { work_id: id.to_string() }]));
    assert_eq!(context.session_state("front").await.unwrap(), mmdb::context::SessionState::Active);
    f.command(id, WorkUserAction::Cancel).unwrap();
    assert_eq!(expirer.expire("front", None).await.unwrap(), Expiry::Expired);
    assert!(matches!(context.session_state("front").await.unwrap(), mmdb::context::SessionState::Expired { .. }));
}
