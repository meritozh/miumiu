use super::*;
use crate::runtime::{context::ContextCoordinator, run::RunEngine};
use crate::tools::{registry::ToolRegistry, types::ToolOutcome};
use crate::work::{
    context::{SaveContent, WorkContext},
    driver::WorkDriver,
    ContentKind, ResearchSpec, WorkCommandRequest, WorkCreateRequest, WorkRuntime, WorkUserAction,
};
use crate::llm::providers::mock::{MockModel, MockStreamEvent};
use miumiu_contracts::model::{ModelClient, ModelError, ModelRequest, ModelResponse, ModelStream};
use std::{path::PathBuf, sync::atomic::{AtomicUsize, Ordering}, time::Duration};

/// The grant dispatch fixes for a read-only reviewer outside the daemon.
fn reviewer_scope() -> crate::harness::ledger::AttemptScope {
    use crate::harness::ledger::{AttemptEffects, AttemptScope, RestartPolicy};
    use miumiu_contracts::permission::{EffectiveMode, InteractionMode};
    AttemptScope {
        mode: EffectiveMode { interaction: InteractionMode::Plan, ..Default::default() },
        restart: RestartPolicy { in_process: false, observable: true, effects: AttemptEffects::ReadOnly },
        unmetered: true,
        ..Default::default()
    }
}

pub(super) fn features() -> FeatureSnapshot {
    crate::features::research_profile().snapshot().unwrap()
}
pub(super) fn runtime(f: &Fixture) -> Arc<WorkRuntime> {
    f.work_runtime()
}
async fn start_driver<M>(
    f: &Fixture,
    rt: &Arc<WorkRuntime>,
    ctx: Arc<ContextCoordinator>,
    runs: Arc<RunEngine>,
    reg: Arc<ToolRegistry>,
    max_active: usize,
    model: M,
) -> Arc<WorkDriver>
where
    M: ModelClient + Clone + 'static,
{
    let ledger = super::execution_tests::ledger(f);
    let sess = super::execution_tests::sessions(f, rt, ctx, reg.clone(), ledger, model).await;
    let harness = sess.harness().clone();
    WorkDriver::start_with_limits(max_active, false, rt.clone(), runs, sess, reg, harness).await.unwrap()
}
async fn boot_driver<M>(
    f: &Fixture,
    max_active: usize,
    model: M,
) -> (Arc<WorkRuntime>, Arc<ContextCoordinator>, Arc<ToolRegistry>, Arc<RunEngine>, Arc<WorkDriver>)
where
    M: ModelClient + Clone + 'static,
{
    let rt = runtime(f);
    let ctx = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let reg = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let driver = start_driver(f, &rt, ctx.clone(), runs.clone(), reg.clone(), max_active, model).await;
    (rt, ctx, reg, runs, driver)
}
pub(super) fn create_request(f: &Fixture) -> WorkCreateRequest {
    WorkCreateRequest {
        related_artifacts: vec![],
        operation_id: OperationId::new(),
        related_work: None,
        spec: ResearchSpec {
            personal_goal: None,
            harness: Default::default(),
            coding: None,
            constraints: vec![],
            goal: "Compare the supplied source and save an evidence-linked report".into(),
            requirements: vec!["Written comparison with sources".into()],
            directories: vec![f.dir.path().canonicalize().unwrap()],
            web_origins: vec![],
            completion: CompletionPolicy::HumanReview,
            budget: WorkBudget { max_model_calls: Some(12), max_tokens: None, max_active_ms: None },
        },
    }
}
fn command(runtime: &WorkRuntime, f: &Fixture, id: WorkId, action: WorkUserAction) -> WorkReceipt {
    runtime.command(features(), id, WorkCommandRequest {
        operation_id: OperationId::new(),
        expected_revision: f.view(id).revision,
        text: "Explicit human action".into(),
        action,
    }).unwrap()
}
fn source(identity: &str) -> SaveContent {
    SaveContent { identity: identity.into(), work_id: None, binding: None, run_id: None, kind: ContentKind::Input, body: "original source text 😀".into(), sources: vec![] }
}
async fn wait_for(f: &Fixture, id: WorkId, phase: WorkPhase) -> WorkView {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let view = f.view(id);
            if view.phase == phase && view.active_run.is_none() { return view; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap_or_else(|_| panic!("expected {phase:?}, got {:?}", f.view(id)))
}

#[derive(Clone)]
struct GateModel {
    inner: MockModel,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
    active: Arc<std::sync::atomic::AtomicUsize>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}
struct ActiveCall(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for ActiveCall {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::SeqCst); }
}
#[async_trait::async_trait]
impl ModelClient for GateModel {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        self.inner.complete(request).await
    }
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
        self.active.fetch_add(1, Ordering::SeqCst);
        let _lease = ActiveCall(self.active.clone());
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        let permit = self.release.acquire().await.unwrap();
        permit.forget();
        self.inner.stream(request).await
    }
}
fn decision_turn(processed: Vec<u64>) -> Vec<MockStreamEvent> {
    vec![
        MockStreamEvent::tool_call("question", "work_request_input", json!({"body":"Waiting for a decision","question":"Proceed?","choices":["Yes","No"],"processed_inputs":processed,"artifacts":[],"new_sources":[]})),
        MockStreamEvent::final_response_with_total_tokens(10),
    ]
}
fn continue_turn(processed: Vec<u64>) -> Vec<MockStreamEvent> {
    vec![
        MockStreamEvent::tool_call("continue", "work_report", json!({"body":"Processed","processed_inputs":processed,"artifacts":[],"new_sources":[],"next":"continue","next_action":"Investigate next detail"})),
        MockStreamEvent::final_response_with_total_tokens(10),
    ]
}

#[test]
fn ready_order_work_context_and_intake_boundaries() {
    let f = Fixture::new();
    let mut expected = Vec::new();
    for at_ms in [2000, 1000] {
        let user = f.user("queue this work");
        let change = crate::work::transition::create(&f.spec(&user, CompletionPolicy::HumanReview), None, &user, at_ms).unwrap();
        expected.push(f.work.commit_reserved(None, &change, OperationId::new(), "queue order", None).unwrap().work_id);
    }
    let f = f.reopen();
    assert_eq!(f.work.store.ready(None, 2).unwrap().items.into_iter().map(|w| w.work_id).collect::<Vec<_>>(), expected);

    let (id, other) = (f.create(CompletionPolicy::HumanReview), f.create(CompletionPolicy::HumanReview));
    let content = WorkContext::new(f.work.store.clone(), f.runtime.clone(), f.db.clone(), f.work.access.clone());
    let first = content.save(source("original")).unwrap();
    assert_eq!(first.pin, content.save(source("original")).unwrap().pin);
    let mut conflict = source("original");
    conflict.body.push('!');
    assert!(matches!(content.save(conflict), Err(WorkError::IdempotencyConflict)));
    assert!(matches!(content.owned(id, &first.pin), Err(WorkError::Unauthorized)));
    content.associate_record(id, &first).unwrap();
    content.associate_record(id, &first).unwrap();
    assert_eq!(content.owned(id, &first.pin).unwrap().pin, first.pin);
    assert!(matches!(content.owned(other, &first.pin), Err(WorkError::Unauthorized)));
    drop(content);
    let f = f.reopen();
    assert_eq!(f.work.context.owned(id, &first.pin).unwrap().pin, first.pin);
    let replacement = Arc::new(Database::create(f.dir.path().join("new-era")).unwrap());
    let switched = super::open_runtime(f.dir.path(), f.runtime.clone(), replacement, "local-user").unwrap();
    assert!(matches!(switched.context.owned(id, &first.pin), Err(WorkError::SourceUnavailable(_))));

    let f = Fixture::new();
    let rt = runtime(&f);
    let request = create_request(&f);
    let wid = rt.create(features(), request.clone()).unwrap().work_id;
    assert_eq!(wid, rt.create(features(), request.clone()).unwrap().work_id);
    let mut changed = request;
    changed.spec.goal.push('!');
    assert!(matches!(rt.create(features(), changed), Err(WorkError::IdempotencyConflict)));
    let initial = f.view(wid);
    assert!(String::from_utf8(rt.read(wid, &initial.spec.authorization_source, 0, 65536).unwrap().bytes).unwrap().contains(&initial.spec.definition.goal));
    let pause = WorkCommandRequest { operation_id: OperationId::new(), expected_revision: initial.revision, text: "Pause".into(), action: WorkUserAction::Pause };
    let receipt = rt.command(features(), wid, pause.clone()).unwrap();
    assert_eq!(receipt.revision, rt.command(features(), wid, pause.clone()).unwrap().revision);
    let stale = WorkCommandRequest { operation_id: OperationId::new(), ..pause };
    assert!(matches!(rt.command(features(), wid, stale.clone()), Err(WorkError::RevisionConflict { actual, .. }) if actual == receipt.revision));
    command(&rt, &f, wid, WorkUserAction::Resume);
    assert!(matches!(rt.command(features(), wid, stale), Err(WorkError::RevisionConflict { expected, actual }) if expected == initial.revision && actual > receipt.revision));
    let third = rt.create(features(), create_request(&f)).unwrap().work_id;
    assert!(matches!(rt.read(third, &initial.spec.authorization_source, 0, 1024), Err(WorkError::Unauthorized)));
    let mut outside = create_request(&f);
    outside.spec.directories = vec![PathBuf::from("/")];
    assert!(rt.create(features(), outside).is_err());
    let mut origin = create_request(&f);
    origin.spec.web_origins = vec!["https://example.com/path".into()];
    assert!(rt.create(features(), origin).is_err());
    // Work never discloses the owner's standing orders or chat history to an external agent.
    for disclose in [(true, false), (false, true)] {
        let mut request = create_request(&f);
        (request.spec.harness.disclose_standing_orders, request.spec.harness.disclose_history) = disclose;
        assert!(matches!(rt.create(features(), request), Err(WorkError::Invalid(message)) if message.contains("standing orders")));
    }
}

#[tokio::test]
async fn driver_lifecycle_waiting_recovery_and_terminal_receipts() {
    let f = Fixture::new();
    let rt = runtime(&f);
    let mut req = create_request(&f);
    req.spec.budget.max_model_calls = Some(2);
    let id = rt.create(features(), req).unwrap().work_id;
    f.internal(id, InternalAction::Assign { session_id: format!("work-{id}-1"), environment_id: None }).unwrap();
    let view = f.view(id);
    let goal = view.spec.authorization_source.clone();
    let artifact = rt.context.save(SaveContent {
        identity: "saved-research-artifact".into(), work_id: Some(id), binding: view.assignment, run_id: None,
        kind: ContentKind::Artifact { artifact_id: "comparison".into(), version: 1, title: "Research result".into() },
        body: "A verified comparison of the supplied original.".into(), sources: vec![goal.clone()],
    }).unwrap();
    let catalog = rt.artifacts(id, None, 1).unwrap();
    assert_eq!(catalog.items.len(), 1);
    assert_eq!(catalog.items[0].pin, artifact.pin);
    assert!(rt.artifacts(id, Some("artifact/another-work/"), 1).is_err());
    let foreign = f.history(HistoryKind::Notice, None, vec![], "foreign transcript");
    let model = MockModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call("bad-source", "work_save_artifact", json!({"artifact_id":"invalid-source","version":1,"title":"bad","body":"no","sources":[foreign]})),
            MockStreamEvent::tool_call("bad-note", "context", json!({"request":{"command":"save_note","text":"no","sources":[foreign]}})),
            MockStreamEvent::tool_call("ask", "work_request_input", json!({"body":"Decision","question":"Which?","choices":["Shutdown","Joining"],"processed_inputs":[1],"artifacts":[],"new_sources":[]})),
            MockStreamEvent::tool_call("after", "unavailable_tool", json!({})),
            MockStreamEvent::final_response_with_total_tokens(70),
        ],
        vec![
            MockStreamEvent::tool_call("deliver", "work_report", json!({"body":"Saved","processed_inputs":[2],"artifacts":[{"requirement":"requirement-1","artifact":artifact.pin,"evidence":[goal]}],"new_sources":[],"next":"deliver","next_action":null})),
            MockStreamEvent::tool_call("late-write", "work_save_artifact", json!({"artifact_id":"forbidden-after-report","version":1,"title":"late","body":"no","sources":[]})),
            MockStreamEvent::final_response_with_total_tokens(90),
        ],
    ]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let tools = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let driver = start_driver(&f, &rt, context, runs, tools.clone(), 1, model.clone()).await;
    let waiting = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
    assert_eq!(model.request_count(), 1);
    let WorkQueryResult::Attention(att) = rt.query(WorkQuery::Attention { work_id: id, after: 0, limit: 50 }).unwrap() else { panic!() };
    assert_eq!(att.items[0].id, waiting.attention.unwrap());
    assert!(!waiting.recovery.contains(&RecoveryReason::UnknownEffects) && rt.artifact(id, "invalid-source", 1).is_err());
    command(&rt, &f, id, WorkUserAction::Pause);
    command(&rt, &f, id, WorkUserAction::Answer { attention: att.items[0].id, expected_attention_revision: att.items[0].revision });
    assert_eq!((f.view(id).phase, model.request_count()), (WorkPhase::Paused, 1));
    command(&rt, &f, id, WorkUserAction::Resume);
    let review = wait_for(&f, id, WorkPhase::Reviewable).await;
    assert_eq!((model.request_count(), review.usage.total_tokens), (2, 160));
    assert!(rt.artifact(id, "forbidden-after-report", 1).is_err());
    let rounds = rt.store.page::<ExecutionRound>(&format!("work/{id}/round/"), None, 50).unwrap().items;
    let calls: Vec<_> = rounds.iter().flat_map(|round| rt.round_receipts(round).unwrap()).collect();
    let ended = |outcome| calls.iter().filter(|c| c.outcome == Some(outcome)).count();
    assert_eq!((rounds.len(), calls.len()), (2, 6));
    assert_eq!((ended(ToolOutcome::Succeeded), ended(ToolOutcome::RejectedBeforeDispatch), ended(ToolOutcome::FailedNoEffect)), (2, 2, 2));
    command(&rt, &f, id, WorkUserAction::Accept { cycle_no: review.cycle_no, spec_revision: review.spec.revision, delivery_version: review.current_delivery.unwrap() });
    assert_eq!(f.view(id).phase, WorkPhase::Completed);
    driver.stop(Duration::from_secs(2)).await.unwrap();
    assert_eq!(rt.artifact(id, "comparison", 1).unwrap().pin, artifact.pin);
    assert_eq!(rt.read(id, &artifact.pin, 0, 65536).unwrap().bytes.len(), artifact.bytes);

    let f2 = Fixture::new();
    let rt2 = runtime(&f2);
    let wid = rt2.create(features(), create_request(&f2)).unwrap().work_id;
    let input = super::execution_tests::reserve(&f2, wid);
    let reg = Arc::new(ToolRegistry::new());
    let runs2 = Arc::new(RunEngine::new(f2.runtime.clone()));
    let grants = crate::work::tools::assemble(&rt2, &input, &f2.view(wid).spec.definition).unwrap();
    let report_tool = grants.iter().find(|t| t.tool.name == "work_request_input").unwrap().tool.handler.clone();
    let mut start = f2.work.claim_execution(&runs2, &reg, input.clone(), grants, None).unwrap().unwrap();
    let ctx2 = ContextCoordinator::new(f2.db.clone(), f2.runtime.clone()).unwrap();
    let round_turn = ctx2.begin_execution(&input, &start.scope.handle(), crate::runtime::conversation::ConversationTurnRecord::for_execution(&input).unwrap(), None).await.unwrap();
    // A call the round recorded but never saw end: its effect is unknown to the settlement.
    round_turn.emit(crate::agent::types::AgentEvent::ToolStart {
        tool_name: "work_save_artifact".into(), tool_call_id: "dangling".into(), arguments: json!({}),
        effect_contract: crate::tools::types::ToolEffectContract::non_idempotent_write(),
    }).await.unwrap();
    drop(round_turn);
    let h = start.scope.handle();
    let inv = crate::tools::types::ToolInvocationContext::new(h.scope(), h.features()).with_run(input.run).with_execution(Some(h.clone())).with_invocation_id("stable-report");
    let payload = json!({"body":"saved","question":"Proceed?","choices":["Yes","No"],"processed_inputs":[1],"artifacts":[],"new_sources":[]});
    let receipt = report_tool.execute(&payload, &inv).await.unwrap();
    assert_eq!(report_tool.execute(&payload, &inv).await.unwrap(), receipt);
    let mut bad = payload;
    bad["body"] = "changed".into();
    assert!(report_tool.execute(&bad, &inv).await.is_err());
    start.run.complete().await.unwrap();
    h.finish_active(1).await.unwrap();
    drop((h, start));
    let m2 = MockModel::default();
    let d2 = start_driver(&f2, &rt2, ctx2, runs2, reg, 1, m2.clone()).await;
    let v2 = f2.view(wid);
    assert!(v2.attention.is_none() && v2.current_delivery.is_none() && v2.recovery.contains(&RecoveryReason::Interrupted) && m2.request_count() == 0);
    assert!(v2.recovery.contains(&RecoveryReason::UnknownEffects), "{:?}", v2.recovery);
    d2.stop(Duration::from_secs(1)).await.unwrap();
}

/// A round settled before its turn closed (a reconciliation, an observation
/// or the projection retry settles the round, then closes the turn; the
/// close may fail) leaves the Work ready while its session still holds that
/// turn. The driver closes the ended round's turn before the next round
/// opens its own, so the next round runs instead of failing on the busy
/// session and sending the Work to recovery.
#[tokio::test]
async fn the_next_round_starts_once_the_driver_closes_a_settled_rounds_turn() {
    use crate::runtime::conversation::ConversationTurnRecord;
    use crate::tools::types::ToolInvocationContext;
    use mmdb::context::{TurnState, TurnStatus};
    let f = Fixture::new();
    let rt = runtime(&f);
    let id = rt.create(features(), create_request(&f)).unwrap().work_id;
    let session = format!("work-{id}-1");
    f.internal(id, InternalAction::Assign { session_id: session.clone(), environment_id: None }).unwrap();
    // The first round reports that the Work continues, and its run ends.
    let input = super::execution_tests::reserve(&f, id);
    let reg = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let grants = crate::work::tools::assemble(&rt, &input, &f.view(id).spec.definition).unwrap();
    let report = grants.iter().find(|t| t.tool.name == "work_report").unwrap().tool.handler.clone();
    let mut start = f.work.claim_execution(&runs, &reg, input.clone(), grants, None).unwrap().unwrap();
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let round_turn = context.begin_execution(&input, &start.scope.handle(), ConversationTurnRecord::for_execution(&input).unwrap(), None).await.unwrap();
    let h = start.scope.handle();
    let inv = ToolInvocationContext::new(h.scope(), h.features()).with_run(input.run.clone()).with_execution(Some(h.clone())).with_invocation_id("continue");
    let payload = json!({"body":"Processed","processed_inputs":[1],"artifacts":[],"new_sources":[],"next":"continue","next_action":"Investigate next detail"});
    round_turn.emit(crate::agent::types::AgentEvent::ToolStart {
        tool_name: "work_report".into(), tool_call_id: "continue".into(), arguments: payload.clone(),
        effect_contract: crate::tools::types::ToolEffectContract::non_idempotent_write(),
    }).await.unwrap();
    let reported = report.execute(&payload, &inv).await.unwrap();
    round_turn.emit(crate::agent::types::AgentEvent::ToolEnd {
        tool_name: "work_report".into(), tool_call_id: "continue".into(), result: reported.to_string(),
        success: true, outcome: ToolOutcome::Succeeded, error: None,
    }).await.unwrap();
    drop(round_turn);
    start.run.complete().await.unwrap();
    h.finish_active(1).await.unwrap();
    drop((h, start));
    // Settled as a late settlement settles it: the Work is ready, the turn still open.
    rt.settle_round(&super::execution_tests::ledger(&f), id).unwrap();
    let ready = f.view(id);
    assert!(ready.active_run.is_none() && ready.recovery.is_empty(), "{ready:?}");
    assert_eq!(context.open_runs(&session).await.unwrap(), [input.run.run_id.clone()]);

    let model = MockModel::from_stream_turns([decision_turn(vec![])]);
    let driver = start_driver(&f, &rt, context.clone(), runs, reg, 1, model.clone()).await;
    let waiting = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
    assert!(waiting.recovery.is_empty(), "{:?}", waiting.recovery);
    assert_eq!(model.request_count(), 1);
    match context.turn_state(&session, &input.run.run_id).await.unwrap() {
        Some(TurnState::Closed(summary)) => assert_eq!(summary.outcome.status, TurnStatus::Completed),
        other => panic!("expected the settled round's turn to be closed, got {other:?}"),
    }
    driver.stop(Duration::from_secs(2)).await.unwrap();
}

#[tokio::test]
async fn shutdown_timeout_reconcile_and_writer_draining() {
    let f = Fixture::new();
    let model = GateModel { inner: MockModel::default(), entered: Arc::new(tokio::sync::Notify::new()), release: Arc::new(tokio::sync::Semaphore::new(0)), active: Arc::new(AtomicUsize::new(0)), calls: Arc::new(AtomicUsize::new(0)) };
    let (rt, ctx, reg, runs, driver) = boot_driver(&f, 1, model.clone()).await;
    let mut req = create_request(&f);
    req.spec.budget.max_tokens = Some(1_000_000);
    let id = rt.create(features(), req).unwrap().work_id;
    tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.unwrap();
    assert!(model.active.load(Ordering::SeqCst) == 1 && driver.stop(Duration::from_millis(30)).await.is_err());
    assert_eq!((model.active.load(Ordering::SeqCst), f.view(id).usage.unsettled_calls, f.view(id).usage.open_segments), (0, 1, 1));
    drop(driver);
    use crate::harness::ledger::AttemptPhase;
    let ledger = super::execution_tests::ledger(&f);
    let run = f.view(id).core.active_run.unwrap();
    let original = ledger.current(&run).unwrap().unwrap();
    // What a handoff reads of the round: the call in flight leaves its tokens
    // out, which leaves the token budget unresolved; without that budget the
    // round's own open segment does not exhaust it.
    {
        use crate::harness::round::Rounds;
        let round = original.work.unwrap();
        let budgeted = rt.meter(round, &WorkBudget { max_tokens: Some(1_000_000), ..Default::default() }).unwrap();
        let usage = f.view(id).usage;
        assert_eq!((budgeted.settled.calls, budgeted.settled.tokens, budgeted.in_flight, budgeted.exhausted), (Some(usage.model_calls), Some(usage.total_tokens), true, true));
        assert!(!rt.meter(round, &WorkBudget::default()).unwrap().exhausted);
    }
    ledger.recover().unwrap();
    runs.recover_incomplete().await.unwrap();
    let quiet = MockModel::default();
    let restarted = start_driver(&f, &rt, ctx, runs, reg, 1, quiet.clone()).await;
    // The builtin round could not survive the restart: it ends Interrupted on its own,
    // with no operator reconcile, and frees its leases.
    let interrupted = ledger.current(&run).unwrap().unwrap();
    assert_eq!((interrupted.key.clone(), interrupted.phase, quiet.request_count()), (original.key, AttemptPhase::Interrupted, 0));
    restarted.reconcile_attempt(&interrupted).await.unwrap();
    // The interrupted model call's usage is unknown, which blocks a token-budgeted Work...
    let blocked = f.view(id);
    assert!(blocked.recovery.contains(&RecoveryReason::UsageUncertain) && blocked.usage.unsettled_calls == 1, "{:?}", blocked.recovery);
    let reserved = blocked.usage.reserved_tokens;
    // ...until the user resumes it, which charges the call at its reserved upper bound.
    command(&rt, &f, id, WorkUserAction::Resume);
    let resumed = f.view(id);
    assert!(!resumed.recovery.contains(&RecoveryReason::UsageUncertain), "{:?}", resumed.recovery);
    assert!(reserved > 0 && resumed.usage.total_tokens >= reserved);
    restarted.stop(Duration::from_secs(1)).await.unwrap();

    let f_fail = Fixture::new();
    let m_fail = GateModel { inner: MockModel::default(), entered: Arc::new(tokio::sync::Notify::new()), release: Arc::new(tokio::sync::Semaphore::new(0)), active: Arc::new(AtomicUsize::new(0)), calls: Arc::new(AtomicUsize::new(0)) };
    let (rt_fail, _, _, _, d_fail) = boot_driver(&f_fail, 1, m_fail.clone()).await;
    rt_fail.create(features(), create_request(&f_fail)).unwrap();
    tokio::time::timeout(Duration::from_secs(15), m_fail.entered.notified()).await.unwrap();
    f_fail.work.store.fail_commit_ack.store(true, Ordering::SeqCst);
    assert!(tokio::time::timeout(Duration::from_secs(3), d_fail.stop(Duration::from_secs(2))).await.unwrap().is_err());
    assert_eq!(m_fail.active.load(Ordering::SeqCst), 0);
    assert!(rt_fail.create(features(), create_request(&f_fail)).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_drains_disconnected_work_and_context_writers() {
    use mmdb::context::{ContextAccess, HistoryInput, HistoryKind};
    use mmdb::Actor;
    let f = Fixture::new();
    let (rt, ctx, _, _, driver) = boot_driver(&f, 1, MockModel::default()).await;
    let wid = rt.create(features(), create_request(&f)).unwrap().work_id;
    let (w_in_tx, w_in_rx) = tokio::sync::oneshot::channel();
    let (w_rel_tx, w_rel_rx) = std::sync::mpsc::channel();
    let owner = rt.clone();
    let caller = tokio::spawn(async move {
        let content = owner.context.clone();
        owner.blocking(move || { w_in_tx.send(()).unwrap(); w_rel_rx.recv().unwrap(); content.save(SaveContent { identity: "disconnected".into(), work_id: Some(wid), binding: None, run_id: None, kind: ContentKind::Source { location: "fixture".into(), truncated: false }, body: "saved".into(), sources: vec![] }).map_err(Into::into) }).await
    });
    let (c_in_tx, c_in_rx) = tokio::sync::oneshot::channel();
    let (c_rel_tx, c_rel_rx) = std::sync::mpsc::channel();
    let cwriter = ctx.clone();
    let ccaller = tokio::spawn(async move {
        cwriter.call(ContextAccess::new("local-user", Actor::System), move |store| {
            c_in_tx.send(()).unwrap(); c_rel_rx.recv().unwrap();
            store.append_history(OperationId::new(), HistoryInput { session: "cancelled-writer".into(), topic_id: None, event_id: "e".into(), scope: mmdb::Scope::Personal, kind: HistoryKind::Notice, turn: mmdb::context::TurnMark::once(mmdb::context::TurnKind::Notice), media_type: "text/plain".into(), occurred_at_ms: 1, sources: vec![], expected_sequence: None }, b"ok".as_slice())
        }).await
    });
    w_in_rx.await.unwrap(); c_in_rx.await.unwrap();
    caller.abort(); ccaller.abort();
    let _ = caller.await; let _ = ccaller.await;
    let stopping = driver.clone();
    let mut stop = tokio::spawn(async move { stopping.stop(Duration::from_secs(2)).await });
    assert!(tokio::time::timeout(Duration::from_millis(25), &mut stop).await.is_err());
    w_rel_tx.send(()).unwrap(); c_rel_tx.send(()).unwrap();
    stop.await.unwrap().unwrap();
    assert!(rt.context.list(wid, None, 50).unwrap().items.iter().any(|r| matches!(&r.kind, ContentKind::Source { location, .. } if location == "fixture")));
    assert_eq!(f.db.context(ContextAccess::new("local-user", Actor::System)).unwrap().history_position("cancelled-writer").unwrap(), 1);
}

#[tokio::test]
async fn two_works_rotate_and_answer_priority_cannot_starve_the_other_work() {
    let f = Fixture::new();
    let model = GateModel {
        inner: MockModel::from_stream_turns([continue_turn(vec![1]), decision_turn(vec![1]), decision_turn(vec![]), continue_turn(vec![2]), decision_turn(vec![]), decision_turn(vec![2])]),
        entered: Arc::new(tokio::sync::Notify::new()), release: Arc::new(tokio::sync::Semaphore::new(0)), active: Default::default(), calls: Default::default(),
    };
    let (rt, _, _, _, driver) = boot_driver(&f, 1, model.clone()).await;
    let (a, b) = (rt.create(features(), create_request(&f)).unwrap().work_id, rt.create(features(), create_request(&f)).unwrap().work_id);
    tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.unwrap();
    model.release.add_permits(3);
    wait_for(&f, a, WorkPhase::NeedsAnswer).await;
    wait_for(&f, b, WorkPhase::NeedsAnswer).await;
    while tokio::time::timeout(Duration::from_millis(1), model.entered.notified()).await.is_ok() {}
    for id in [a, b] {
        let cur = f.view(id).attention.unwrap();
        let WorkQueryResult::Attention(p) = rt.query(WorkQuery::Attention { work_id: id, after: cur - 1, limit: 1 }).unwrap() else { panic!() };
        command(&rt, &f, id, WorkUserAction::Answer { attention: p.items[0].id, expected_attention_revision: p.items[0].revision });
        if id == a { tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.unwrap(); }
    }
    model.release.add_permits(3);
    wait_for(&f, a, WorkPhase::NeedsAnswer).await;
    wait_for(&f, b, WorkPhase::NeedsAnswer).await;
    assert_eq!(model.calls.load(Ordering::SeqCst), 6);
    for (request, expected) in model.inner.requests().iter().zip([a, b, a, a, a, b]) {
        assert!(serde_json::to_string(&request.messages).unwrap().contains(&expected.to_string()));
    }
    driver.stop(Duration::from_secs(2)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b3_two_slots_overlap_and_a_waiter_releases_its_slot() {
    let f = Fixture::new();
    let model = GateModel {
        inner: MockModel::from_stream_turns([decision_turn(vec![1]), decision_turn(vec![1]), decision_turn(vec![1])]),
        active: Default::default(), calls: Default::default(), entered: Default::default(), release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (rt, _, _, _, driver) = boot_driver(&f, 2, model.clone()).await;
    let [a, b, c] = ["first", "second", "third"].map(|name| {
        let root = f.dir.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let mut req = create_request(&f);
        req.spec.directories = vec![root];
        rt.create(features(), req).unwrap().work_id
    });
    let wait_calls = |n| {
        let model = model.clone();
        async move { tokio::time::timeout(Duration::from_secs(30), async { while model.calls.load(Ordering::SeqCst) != n { tokio::time::sleep(Duration::from_millis(10)).await; } }).await.unwrap(); }
    };
    wait_calls(2).await;
    assert_eq!((model.active.load(Ordering::SeqCst), f.view(a).phase, f.view(b).phase, f.view(c).phase), (2, WorkPhase::Running, WorkPhase::Running, WorkPhase::Queued));
    model.release.add_permits(1);
    wait_calls(3).await;
    assert!(model.active.load(Ordering::SeqCst) == 2 && [a, b].iter().any(|id| f.view(*id).phase == WorkPhase::NeedsAnswer));
    model.release.add_permits(2);
    for id in [a, b, c] { assert_eq!(wait_for(&f, id, WorkPhase::NeedsAnswer).await.usage.model_calls, 1); }
    driver.stop(Duration::from_secs(5)).await.unwrap();
}

/// Git isolated like the checkout broker's runner, so a hook's GIT_DIR or
/// GIT_INDEX_FILE and the user's Git config never reach the fixture.
fn isolated_git(cwd: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(cwd)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"])
        .args(["-c", "user.name=local", "-c", "user.email=test@invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A request for read-only Work on a Git checkout under `f`, which the Work
/// names as its harness workspace: `value.txt` is committed as "pinned text"
/// and then edited to "edited text" in the working copy. Returns the checkout
/// root, its commit and the request.
fn git_checkout_request(f: &Fixture) -> (PathBuf, String, WorkCreateRequest) {
    let repo = f.dir.path().canonicalize().unwrap().join("checkout");
    std::fs::create_dir(&repo).unwrap();
    isolated_git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("value.txt"), "pinned text\n").unwrap();
    isolated_git(&repo, &["add", "value.txt"]);
    isolated_git(&repo, &["commit", "-qm", "base"]);
    let commit = isolated_git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("value.txt"), "edited text\n").unwrap();
    let mut req = create_request(f);
    req.spec.directories = vec![repo.clone()];
    (req.spec.harness.workspace, req.spec.harness.interaction_mode) = (Some(repo.clone()), Some(miumiu_contracts::permission::InteractionMode::Plan));
    (repo, commit, req)
}

/// A read-only round on a fixed Git checkout runs on the builtin harness with
/// the round's pinned source: its attempt records the admitted revision, and
/// the model's file read returns that revision, not the edited working copy.
/// In plan the round still sees its report and question tools, which only
/// write Work's own records.
#[tokio::test]
async fn a_read_only_round_on_a_git_checkout_reads_its_pinned_revision() {
    let f = Fixture::new();
    let (_, commit, req) = git_checkout_request(&f);
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("read", "read_file", json!({"path": "value.txt"})), MockStreamEvent::final_response_with_total_tokens(10)],
        decision_turn(vec![1]),
    ]);
    let (rt, _, _, _, driver) = boot_driver(&f, 1, model.clone()).await;
    let id = rt.create(features(), req).unwrap().work_id;
    wait_for(&f, id, WorkPhase::NeedsAnswer).await;
    driver.stop(Duration::from_secs(5)).await.unwrap();

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let read = requests[0].tools.iter().find(|t| t.name == "read_file").expect("the round can read its checkout");
    assert!(read.description.contains("fixed Git revision"), "{}", read.description);
    let seen: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(seen.contains(&"work_report") && seen.contains(&"work_request_input"), "{seen:?}");
    let result = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(result.contains("pinned text") && !result.contains("edited text"), "{result}");
    let rounds = rt.store.page::<ExecutionRound>(&format!("work/{id}/round/"), None, 50).unwrap().items;
    let attempt = super::execution_tests::ledger(&f).current(&rounds[0].run_id).unwrap().unwrap();
    assert_eq!((attempt.decision.selected.as_deref(), attempt.scope.checkout_revision.as_deref()), (Some("builtin"), Some(commit.as_str())));
}

/// A round's attempt runs under its owner's limits, and the owner `reopen`
/// rebuilds for that attempt after a restart is the one the round ran with:
/// the same limits and the same disclosure.
#[tokio::test]
async fn a_reopened_round_owner_is_the_one_its_attempt_ran_with() {
    use crate::harness::round::{RoundOwner, Rounds};
    let f = Fixture::new();
    let rt = runtime(&f);
    let mut req = create_request(&f);
    req.spec.budget.max_tokens = Some(9_000);
    let id = rt.create(features(), req).unwrap().work_id;
    let input = super::execution_tests::reserve(&f, id);
    let tools = Arc::new(ToolRegistry::new());
    let start = super::execution_tests::claim(&f, &tools, input.clone(), vec![]);
    let live = start.review.clone();
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("round answer"), MockStreamEvent::final_response_with_total_tokens(10)]]);
    let ledger = super::execution_tests::ledger(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let sessions = super::execution_tests::sessions(&f, &rt, context, tools, ledger.clone(), model).await;
    let _ = sessions.run_work(start).await;
    let attempt = ledger.current(&input.run.run_id).unwrap().unwrap();
    assert_eq!(live.limits().budget, WorkBudget { max_model_calls: Some(12), max_tokens: Some(9_000), max_active_ms: None });
    assert_eq!((attempt.work, &attempt.scope.owner_budget, &attempt.scope.work_root), (input.run.work, &live.limits().budget, &live.limits().root));

    let reopened = rt.clone().reopen(&attempt).unwrap();
    assert_eq!(reopened.limits(), live.limits());
    let disclosed = live.disclose().await.unwrap();
    assert!(disclosed.contains("Compare the supplied source"), "{disclosed}");
    assert_eq!(reopened.disclose().await.unwrap(), disclosed);
}

/// An external driver's answer for a read-only round on a Git checkout
/// settles through the round's owner: the file it cites is read at the
/// checkout's commit, not from the edited working copy, and the report reaches
/// the round. After a restart, the owner `reopen` rebuilds for the attempt
/// passes the check recovery makes before it settles a recovered answer (it
/// authorizes the attempt's checkout and admits external drivers), settles
/// that answer into the same report, and submitting it again is accepted.
#[tokio::test]
async fn an_external_answer_on_a_git_checkout_reaches_its_round_as_the_report() {
    use crate::harness::{ledger::AttemptScope, round::{RoundOwner, Rounds}, RoutingDecision};
    use crate::tools::pinned_checkout::Checkout;
    let f = Fixture::new();
    let rt = runtime(&f);
    let (repo, commit, req) = git_checkout_request(&f);
    let id = rt.create(features(), req).unwrap().work_id;
    let input = super::execution_tests::reserve(&f, id);
    let start = super::execution_tests::claim(&f, &ToolRegistry::new(), input.clone(), vec![]);
    let _context = super::execution_tests::deliver(&f, &start).await;
    let live = &start.review;
    assert_eq!((live.limits().root.as_ref(), live.limits().external_exclusion), (Some(&repo), None));
    // The attempt an external driver runs the round as, on the admitted commit.
    let decision = RoutingDecision {
        policy_version: 1,
        host: "local".into(),
        advice: None,
        selected: Some("codex".into()),
        reason: "external review".into(),
        candidates: vec![],
        workspace: Some(repo.clone()),
        profile_rev: None,
    };
    let scope = AttemptScope { checkout_revision: Some(commit.clone()), workspace: Some(repo.clone()), ..reviewer_scope() };
    let attempt = super::execution_tests::ledger(&f).dispatch(&input.run, None, decision, scope).unwrap();

    let [(requirement, _)] = input.requirements.iter().collect::<Vec<_>>()[..] else { panic!("{:?}", input.requirements) };
    let processed: Vec<_> = input.inputs.iter().map(|i| i.input_id).collect();
    assert!(!processed.is_empty());
    let answer = json!({
        "summary": "value.txt is the pinned text",
        "processed_inputs": processed,
        "artifacts": [{"requirement": requirement, "body": "The committed value is the pinned text.", "paths": ["value.txt"]}],
    })
    .to_string();
    let checkout = Checkout::open(&repo).await.unwrap();
    let owned = live.settle_answer(&attempt.key.attempt_id, &answer, &checkout).await.unwrap();
    let draft = crate::work::ReportDraft::from_owner_report(&owned).unwrap();
    let [source] = &draft.new_sources[..] else { panic!("{draft:?}") };
    assert_eq!(String::from_utf8(rt.read(id, source, 0, 65536).unwrap().bytes).unwrap(), "pinned text\n");
    let ContentKind::Source { location, .. } = rt.content_record(id, source).unwrap().kind else { panic!("cited file is not a source") };
    assert!(location.starts_with(&format!("git:{commit}:value.txt#")), "{location}");
    live.submit(&attempt.key.attempt_id, &owned).await.unwrap();
    let report: ReportProposal = rt.store.require(&super::super::store::report_key(id, &input.run.run_id)).unwrap();
    assert_eq!((report.run_id.as_str(), Some(report.binding), &report.draft), (input.run.run_id.as_str(), input.run.work, &draft));

    let reopened = rt.clone().reopen(&attempt).unwrap();
    assert_eq!((reopened.limits().root.as_ref(), reopened.limits().external_exclusion), (attempt.scope.workspace.as_ref(), None));
    assert_eq!(reopened.settle_answer(&attempt.key.attempt_id, &answer, &checkout).await.unwrap(), owned);
    reopened.submit(&attempt.key.attempt_id, &owned).await.unwrap();
}

/// A valid report of `input`'s round on `git_checkout_request`'s checkout,
/// citing value.txt.
fn checkout_answer(input: &crate::runtime::execution::ExecutionInput) -> String {
    let [(requirement, _)] = input.requirements.iter().collect::<Vec<_>>()[..] else { panic!("{:?}", input.requirements) };
    let processed: Vec<_> = input.inputs.iter().map(|i| i.input_id).collect();
    json!({
        "summary": "value.txt is the pinned text",
        "processed_inputs": processed,
        "artifacts": [{"requirement": requirement, "body": "The committed value is the pinned text.", "paths": ["value.txt"]}],
    })
    .to_string()
}

/// A read-only round on a Git checkout runs on a driver outside the daemon,
/// which commits to the checkout before it answers. The answer no longer
/// describes the commit the attempt was admitted on, so the attempt fails and
/// the round gets no report.
#[tokio::test]
async fn an_external_answer_after_its_checkout_moved_fails_without_a_report() {
    use crate::harness::{fake::{Ending, FakeDriver, Script, Step}, ledger::AttemptPhase};
    let f = Fixture::new();
    let rt = runtime(&f);
    let (repo, commit, mut req) = git_checkout_request(&f);
    // An unmetered driver keeps no hard budget.
    (req.spec.budget, req.spec.harness.fixed) = (WorkBudget::default(), Some("fake".into()));
    let id = rt.create(features(), req).unwrap().work_id;
    let input = super::execution_tests::reserve(&f, id);
    let tools = Arc::new(ToolRegistry::new());
    let start = super::execution_tests::claim(&f, &tools, input.clone(), vec![]);
    let moved = Step::Act(Box::new(move || {
        std::fs::write(repo.join("other.txt"), "moved\n").unwrap();
        isolated_git(&repo, &["add", "other.txt"]);
        isolated_git(&repo, &["commit", "-qm", "moved"]);
    }));
    let fake = Arc::new(FakeDriver::new("fake", [Script { steps: vec![Step::Accept, moved], ending: Ending::Answer(checkout_answer(&input)) }]));
    let ledger = super::execution_tests::ledger(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let model = MockModel::from_stream_turns(Vec::new());
    let sessions = super::execution_tests::sessions_over(&f, &rt, context, tools, ledger.clone(), model, vec![fake.clone()]).await;
    let _ = sessions.run_work(start).await;

    let attempt = ledger.current(&input.run.run_id).unwrap().unwrap();
    assert_eq!((attempt.decision.selected.as_deref(), attempt.scope.checkout_revision.as_deref()), (Some("fake"), Some(commit.as_str())));
    let report = attempt.report.unwrap();
    assert_eq!(attempt.phase, AttemptPhase::Failed);
    assert!(report.error.as_deref().is_some_and(|e| e.contains("checkout changed since dispatch")), "{:?}", report.error);
    assert!(report.owner_report.is_none());
    let proposal: Option<ReportProposal> = rt.store.get(&super::super::store::report_key(id, &input.run.run_id)).unwrap();
    assert!(proposal.is_none());
}

/// A round's active time stops a driver outside the daemon too: a time
/// limit no longer keeps it out of routing, and once the Work may stay
/// active no longer the host stops the attempt. The answer the driver gives
/// after that is cancelled, and the round gets no report.
#[tokio::test]
async fn a_rounds_active_time_stops_a_driver_outside_the_daemon() {
    use crate::harness::{fake::{Ending, FakeDriver, Script, Step}, ledger::AttemptPhase};
    let f = Fixture::new();
    let rt = runtime(&f);
    let (_, _, mut req) = git_checkout_request(&f);
    // The clock starts at the claim, and routing to the driver takes a few
    // hundred milliseconds beside other tests: the budget outlasts that.
    (req.spec.budget, req.spec.harness.fixed) = (WorkBudget { max_active_ms: Some(2000), ..Default::default() }, Some("fake".into()));
    let id = rt.create(features(), req).unwrap().work_id;
    let input = super::execution_tests::reserve(&f, id);
    let tools = Arc::new(ToolRegistry::new());
    let start = super::execution_tests::claim(&f, &tools, input.clone(), vec![]);
    let fake = Arc::new(FakeDriver::new("fake", [Script { steps: vec![Step::Accept, Step::AwaitStop], ending: Ending::Answer(checkout_answer(&input)) }]));
    let ledger = super::execution_tests::ledger(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let sessions = super::execution_tests::sessions_over(&f, &rt, context, tools, ledger.clone(), MockModel::from_stream_turns(Vec::new()), vec![fake.clone()]).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), sessions.run_work(start)).await.expect("the round's active time stops the driver");

    let attempt = ledger.current(&input.run.run_id).unwrap().unwrap();
    assert_eq!(attempt.decision.selected.as_deref(), Some("fake"));
    assert!(fake.runs.lock().unwrap()[0].stopped);
    assert_eq!(attempt.phase, AttemptPhase::Cancelled, "{:?}", attempt.report);
    let proposal: Option<ReportProposal> = rt.store.get(&super::super::store::report_key(id, &input.run.run_id)).unwrap();
    assert!(proposal.is_none());
}

/// An ACP agent named `agy` whose scripted agent answers `answer`, and the
/// agent, to see what it was asked.
fn acp_agy(f: &Fixture, answer: &'static str) -> (Arc<dyn crate::harness::HarnessDriver>, crate::harness::drivers::acp_peer::ScriptedAgent) {
    use crate::harness::drivers::acp_peer::{Prompted, Script, ScriptedAgent};
    let agent = ScriptedAgent::new(Script::answering([Prompted::Answer { chunks: vec![answer], stop: agent_client_protocol::v1::schema::StopReason::EndTurn }]));
    let mode = |id: &str| Some(id.to_owned());
    let entry = plugin_config::AcpAgentConfig {
        command: "agy".into(),
        args: Vec::new(),
        env: Vec::new(),
        model: None,
        modes: plugin_config::AcpModes { plan: mode("plan"), approval_required: mode("default"), auto_accept_edits: mode("default"), auto: mode("auto"), full_access: mode("auto") },
    };
    let sandbox = crate::tools::sandbox::Sandbox::new(f.dir.path().to_owned(), Default::default()).unwrap();
    (Arc::new(crate::harness::AcpDriver::new("agy".into(), entry, Box::new(agent.clone()), sandbox)), agent)
}

/// What a probe of an ACP agent says of every Work round.
const ACP_RUNS_NO_WORK: &str = "an ACP agent runs no Work round";

/// An ACP agent runs no Work round (O9): agy's plan mode answers with a plan
/// that waits for confirmation, not the round's report. A research round
/// pinned to one is blocked at routing before anything is dispatched: the
/// agent's candidate says why, the agent is never started and the round gets
/// no report. Settled, the round leaves the Work interrupted, waiting for the
/// owner.
#[tokio::test]
async fn a_research_round_pinned_to_an_acp_agent_is_blocked_before_dispatch() {
    use crate::harness::RoutingDecision;
    let f = Fixture::new();
    let rt = runtime(&f);
    let (_, _, mut req) = git_checkout_request(&f);
    // An unmetered driver keeps no hard budget; the Work names no mode.
    (req.spec.budget, req.spec.harness.fixed, req.spec.harness.interaction_mode) = (WorkBudget::default(), Some("agy".into()), None);
    let id = rt.create(features(), req).unwrap().work_id;
    let input = super::execution_tests::reserve(&f, id);
    let tools = Arc::new(ToolRegistry::new());
    let start = super::execution_tests::claim(&f, &tools, input.clone(), vec![]);
    let (agy, agent) = acp_agy(&f, Box::leak(checkout_answer(&input).into_boxed_str()));
    let ledger = super::execution_tests::ledger(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let sessions = super::execution_tests::sessions_over(&f, &rt, context, tools, ledger.clone(), MockModel::from_stream_turns(Vec::new()), vec![agy]).await;
    let ran = tokio::time::timeout(Duration::from_secs(30), sessions.run_work(start)).await.expect("the round ends");
    assert!(ran.is_err(), "routing ran the pinned round");

    assert!(ledger.current(&input.run.run_id).unwrap().is_none(), "an attempt was dispatched");
    let events = ledger.events(&input.run.run_id, 0, 16).unwrap();
    let blocked = events.iter().find(|event| event.kind == "routing_blocked").expect("routing blocks the round");
    let decision: RoutingDecision = serde_json::from_value(blocked.payload.clone()).unwrap();
    let [candidate] = &decision.candidates[..] else { panic!("{decision:?}") };
    assert_eq!(decision.selected, None);
    assert_eq!(
        (candidate.profile_id.as_str(), candidate.available, candidate.reason.as_deref(), candidate.detail.as_deref()),
        ("agy", false, Some("unavailable"), Some(ACP_RUNS_NO_WORK))
    );
    {
        let seen = agent.seen.lock().unwrap();
        assert!(seen.new_sessions.is_empty() && seen.prompts.is_empty(), "the agent was started");
    }
    let proposal: Option<ReportProposal> = rt.store.get(&super::super::store::report_key(id, &input.run.run_id)).unwrap();
    assert!(proposal.is_none());

    rt.settle_round(&ledger, id).unwrap();
    let work = rt.store.work(id).unwrap();
    assert!(work.active_run.is_none() && work.outcome.is_none(), "{work:?}");
    assert!(work.recovery.contains(&RecoveryReason::Interrupted), "{:?}", work.recovery);
}

/// A research round that only prefers an ACP agent runs on another harness:
/// the agent's candidate is unavailable for a Work round, so routing passes
/// over it and dispatches the round to the builtin default, never starting
/// the agent. How the builtin's round ends is not this test's concern.
#[tokio::test]
async fn a_research_round_preferring_an_acp_agent_runs_on_the_builtin() {
    let f = Fixture::new();
    let rt = runtime(&f);
    let (_, _, mut req) = git_checkout_request(&f);
    // No hard budget, so the agent's candidate reaches its probe.
    (req.spec.budget, req.spec.harness.preference) = (WorkBudget::default(), Some("agy".into()));
    let id = rt.create(features(), req).unwrap().work_id;
    let input = super::execution_tests::reserve(&f, id);
    let tools = Arc::new(ToolRegistry::new());
    let start = super::execution_tests::claim(&f, &tools, input.clone(), vec![]);
    let (agy, agent) = acp_agy(&f, Box::leak(checkout_answer(&input).into_boxed_str()));
    let ledger = super::execution_tests::ledger(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let sessions = super::execution_tests::sessions_over(&f, &rt, context, tools, ledger.clone(), MockModel::from_stream_turns(Vec::new()), vec![agy]).await;
    let _ = tokio::time::timeout(Duration::from_secs(30), sessions.run_work(start)).await.expect("the round ends");

    let attempt = ledger.current(&input.run.run_id).unwrap().expect("the round was dispatched");
    assert_eq!((attempt.decision.selected.as_deref(), attempt.decision.reason.as_str()), (Some("builtin"), "builtin_default"));
    let candidate = attempt.decision.candidates.iter().find(|c| c.profile_id == "agy").expect("the agent is a candidate");
    assert_eq!((candidate.available, candidate.reason.as_deref(), candidate.detail.as_deref()), (false, Some("unavailable"), Some(ACP_RUNS_NO_WORK)));
    let seen = agent.seen.lock().unwrap();
    assert!(seen.new_sessions.is_empty() && seen.prompts.is_empty(), "the agent was started");
}

/// A restart left a round's attempt on a driver outside the daemon awaiting
/// reconciliation, and the driver reports the answer it gave. The answer
/// settles into the round's report only while the owner `reopen` rebuilds
/// still authorizes the checkout the attempt ran on; for an attempt on
/// another directory it stays undecided.
#[tokio::test]
async fn a_recovered_answer_settles_only_on_the_checkout_its_reopened_owner_covers() {
    use crate::harness::{fake::{Ending, FakeDriver}, ledger::{AttemptPhase, AttemptScope}, RoutingDecision};
    for covered in [true, false] {
        let f = Fixture::new();
        let rt = runtime(&f);
        let (repo, commit, req) = git_checkout_request(&f);
        let id = rt.create(features(), req).unwrap().work_id;
        let input = super::execution_tests::reserve(&f, id);
        let tools = Arc::new(ToolRegistry::new());
        let start = super::execution_tests::claim(&f, &tools, input.clone(), vec![]);
        let _context = super::execution_tests::deliver(&f, &start).await;
        let workspace = if covered { repo.clone() } else { f.dir.path().canonicalize().unwrap() };
        let decision = RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected: Some("fake".into()),
            reason: "fixed".into(),
            candidates: vec![],
            workspace: Some(workspace.clone()),
            profile_rev: Some("fake-rev".into()),
        };
        let scope = AttemptScope { checkout_revision: Some(commit.clone()), workspace: Some(workspace), ..reviewer_scope() };
        let ledger = super::execution_tests::ledger(&f);
        let attempt = ledger.dispatch(&input.run, None, decision.clone(), scope).unwrap();
        ledger.accepted(&attempt.key, Some(FakeDriver::binding(&attempt.key, &decision))).unwrap();
        let [recovered] = &ledger.recover().unwrap()[..] else { panic!("one attempt was open") };
        assert_eq!(recovered.phase, AttemptPhase::NeedsReconciliation);
        let fake = Arc::new(FakeDriver::new("fake", []));
        fake.observes(Ending::Answer(checkout_answer(&input)));
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let model = MockModel::from_stream_turns(Vec::new());
        let sessions = super::execution_tests::sessions_over(&f, &rt, context, tools, ledger.clone(), model, vec![fake]).await;

        let now = ledger.current(&input.run.run_id).unwrap().unwrap();
        if covered {
            assert_eq!(now.phase, AttemptPhase::Settled);
            assert!(now.report.unwrap().owner_report.is_some());
        } else {
            assert_eq!(now.phase, AttemptPhase::NeedsReconciliation);
            let refused = sessions.harness().refresh_observation(&attempt.key).await.unwrap_err();
            assert_eq!(refused.to_string(), "Work grant no longer covers original checkout");
            assert_eq!(ledger.current(&input.run.run_id).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation);
        }
    }
}

#[cfg(feature = "feature-workspace-write")]
mod b1 {
    use super::*;
    use crate::work::{environment, CodingProject, EnvironmentStatus, WorkRuntime};
    use std::{fs, path::Path, process::Command};

    fn git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git").current_dir(cwd).args(["-c", "core.hooksPath=/dev/null", "-c", "user.name=local", "-c", "user.email=test@invalid"]).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    fn repo(f: &Fixture) -> PathBuf {
        let repo = f.dir.path().canonicalize().unwrap().join("sample");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("value.txt"), "source\n").unwrap();
        git(&repo, &["add", "value.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        repo
    }
    fn coding(rt: &WorkRuntime, f: &Fixture, repo: &Path, shell: bool) -> (WorkId, CodingProject) {
        let mut r = create_request(f);
        r.spec.directories.clear();
        r.spec.coding = Some(CodingProject { repository: repo.into(), base: "HEAD".into(), shell });
        let id = rt.create(crate::features::standard_snapshot(), r).unwrap().work_id;
        let spec = rt.store.spec(id, 1).unwrap();
        (id, CodingProject::from_resources(&spec.definition.mandate.resources).unwrap().clone())
    }

    #[test]
    fn validation_hashes_declared_ignored_inputs_without_copying_them() {
        let f = Fixture::new();
        let rt = runtime(&f);
        let r = repo(&f);
        fs::write(r.join(".gitignore"), "local.conf\n").unwrap();
        fs::write(r.join("image.bin"), vec![8; 513 * 1024]).unwrap();
        git(&r, &["add", ".gitignore", "image.bin"]);
        git(&r, &["commit", "-qm", "fixtures"]);
        let (work, project) = coding(&rt, &f, &r, false);
        let mut env = rt.prepare_environment(work, &project).unwrap();
        env.validation_inputs.insert("local.conf".into());
        fs::write(env.directory.join("local.conf"), "secret-one").unwrap();
        let before = env.version(rt.sandbox()).unwrap();
        assert!(before.files.contains_key("image.bin") && before.files.contains_key("local.conf") && !before.added_files.contains_key("local.conf"));
        assert!(!serde_json::to_string(&before).unwrap().contains("secret-one"));
        fs::write(env.directory.join("local.conf"), "secret-two").unwrap();
        assert_ne!(env.version(rt.sandbox()).unwrap().digest, before.digest);
    }

    #[cfg(feature = "feature-shell")]
    #[test]
    fn b1_worktree_ownership_versions_and_reconciliation() {
        use crate::work::{context::put, store::NAMESPACE, EnvironmentRecord};
        let f = Fixture::new();
        let rt = runtime(&f);
        let r = repo(&f);
        let (a, pa) = coding(&rt, &f, &r, true);
        let (b, pb) = coding(&rt, &f, &r, false);
        let ae = rt.prepare_environment(a, &pa).unwrap();
        let be = rt.prepare_environment(b, &pb).unwrap();
        assert!(ae.id == rt.prepare_environment(a, &pa).unwrap().id && ae.id != be.id);
        let (afd, bfd) = (ae.root_handle(rt.sandbox()).unwrap(), be.root_handle(rt.sandbox()).unwrap());
        let p = Path::new("value.txt");
        environment::write(&afd, p, b"left").unwrap();
        environment::write(&bfd, p, b"right").unwrap();
        assert_eq!((fs::read(r.join(p)).unwrap(), environment::read(&afd, p).unwrap(), environment::read(&bfd, p).unwrap()), (b"source\n".to_vec(), b"left".to_vec(), b"right".to_vec()));
        let ver = ae.version(rt.sandbox()).unwrap().digest;
        fs::write(ae.directory.join("new.txt"), "additional").unwrap();
        assert_ne!(ver, ae.version(rt.sandbox()).unwrap().digest);
        std::os::unix::fs::symlink(&r, ae.directory.join("foreign")).unwrap();
        for bad in ["foreign/value.txt", "../value.txt", ".git", "/etc/passwd"] {
            assert!(environment::write(&afd, Path::new(bad), b"attack").is_err());
        }
        assert!(rt.prepare_environment(a, &pa).is_err());
        git(&ae.directory, &["update-index", "--assume-unchanged", "value.txt"]);
        assert!(ae.version(rt.sandbox()).is_err());
        git(&ae.directory, &["update-index", "--no-assume-unchanged", "value.txt"]);
        drop((afd, bfd, rt));
        let f = f.reopen();
        let rt = runtime(&f);
        assert!(rt.environment(a).unwrap().is_some() && rt.environment(b).unwrap().is_some());

        let f2 = Fixture::new();
        let rt2 = runtime(&f2);
        let r2 = repo(&f2);
        let (work, proj) = coding(&rt2, &f2, &r2, false);
        assert_eq!(rt2.store.state.get(NAMESPACE, "meta/schema").unwrap().unwrap().value["version"], crate::work::model::SCHEMA_VERSION);
        let mut env = rt2.prepare_environment(work, &proj).unwrap();
        let key = format!("environment/{work}");
        env.status = EnvironmentStatus::Preparing;
        rt2.store.state.apply(NAMESPACE, vec![put(key.clone(), &env, 2).unwrap()]).unwrap();
        assert_eq!(rt2.prepare_environment(work, &proj).unwrap().id, env.id);
        fs::rename(&env.directory, env.directory.with_extension("moved")).unwrap();
        fs::create_dir(&env.directory).unwrap();
        fs::write(env.directory.join("private"), "keep").unwrap();
        assert!(rt2.prepare_environment(work, &proj).is_err());
        assert_eq!((fs::read(env.directory.join("private")).unwrap(), rt2.store.require::<EnvironmentRecord>(&key).unwrap().id), (b"keep".to_vec(), env.id));
    }

    #[cfg(feature = "feature-shell")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn renamed_child_write_and_ignored_input_govern_delivery_acceptance() {
        use crate::runtime::execution::ExecutionHandle;
        use crate::tools::{registry::ToolRegistry, types::ToolInvocationContext};
        let f = Fixture::new();
        let rt = runtime(&f);
        let r = repo(&f);
        fs::write(r.join(".gitignore"), "local.conf\n").unwrap();
        git(&r, &["add", ".gitignore"]);
        git(&r, &["commit", "-qm", "ignore local"]);
        let (id, project) = coding(&rt, &f, &r, true);
        let env = rt.prepare_environment(id, &project).unwrap();
        f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: Some(env.id.clone()) }).unwrap();
        let input = execution_tests::reserve(&f, id);
        let registry = ToolRegistry::new();
        let mut grants = crate::work::coding_tools::assemble(&rt, &input, &project).unwrap();
        grants.iter_mut().find(|g| g.tool.name == "project_write").unwrap().tool.name = "fixture_write".into();
        let start = execution_tests::claim(&f, &registry, input, grants);
        let _ctx = execution_tests::deliver(&f, &start).await;
        let root = start.scope.handle();
        // Its project edits are workspace edits, its shell a command, its evidence Work's own record.
        use crate::tools::types::ApprovalClass;
        let snapshot = registry.execution_snapshot(&root);
        let class = |name: &str| snapshot.get(name).unwrap().effect.approval;
        assert_eq!(
            [class("fixture_write"), class("project_edit"), class("shell"), class("code_evidence")],
            [ApprovalClass::WorkspaceEdit, ApprovalClass::WorkspaceEdit, ApprovalClass::Command, ApprovalClass::Internal]
        );
        let child = root.child("file-child", &["fixture_write".to_string()].into_iter().collect()).unwrap();
        async fn call(reg: &ToolRegistry, h: &ExecutionHandle, name: &str, id: &str, args: serde_json::Value) -> serde_json::Value {
            let inv = ToolInvocationContext::new(h.scope(), h.features()).with_execution(Some(h.clone())).with_run(h.run().clone()).with_invocation_id(id);
            let res = reg.execution_snapshot(h).execute(name, &args, &inv).await;
            assert!(res.success, "{:?}", res.error);
            res.output
        }
        call(&registry, &child, "fixture_write", "set-config", json!({"path":"local.conf","content":"pass"})).await;
        assert_eq!(call(&registry, &root, "shell", "validate", json!({"verify":true,"validationInputs":["local.conf"],"command":"grep -qx pass local.conf"})).await["verified"], true);
        let frozen = call(&registry, &root, "code_evidence", "freeze", json!({})).await;
        let artifacts: Vec<ArtifactEvidence> = serde_json::from_value(frozen["report_artifacts"].clone()).unwrap();
        crate::work::coding_tools::check_delivery(&f.work.store, f.work.sandbox(), id, &artifacts).unwrap();
        fs::write(env.directory.join("local.conf"), "fail").unwrap();
        assert!(crate::work::coding_tools::check_delivery(&f.work.store, f.work.sandbox(), id, &artifacts).is_err());
    }

    /// A coding Work round with its shell granted, on a host whose data root
    /// (`f.dir/data`, holding `config.json`) is protected as the daemon's own and
    /// keeps the Work's worktrees.
    #[cfg(feature = "feature-shell")]
    struct ShellRound {
        env: crate::work::EnvironmentRecord,
        registry: ToolRegistry,
        root: crate::runtime::execution::ExecutionHandle,
        // The round's tools are offered only while it is claimed and delivered.
        _held: (crate::work::execution::WorkExecutionStart, Arc<ContextCoordinator>),
    }

    #[cfg(feature = "feature-shell")]
    impl ShellRound {
        async fn open(f: &mut Fixture) -> Self {
            use crate::tools::sandbox::{ProtectedPath, Protection, Sandbox};
            let data = f.dir.path().join("data");
            fs::create_dir_all(&data).unwrap();
            fs::write(data.join("config.json"), "api-key").unwrap();
            let protected = [ProtectedPath::new(&data, Protection::DaemonOwned)];
            let sandbox = Sandbox::protecting(f.dir.path().to_owned(), Default::default(), &protected, &[], Default::default()).unwrap();
            f.work = WorkRuntime::with_options(
                f.runtime.clone(), f.db.clone(), "local-user", WorkBudget::default(),
                sandbox, data.join("work-environments"), Some(crate::features::standard_snapshot()),
            ).unwrap();
            let rt = runtime(f);
            let r = repo(f);
            let (id, project) = coding(&rt, f, &r, true);
            let env = rt.prepare_environment(id, &project).unwrap();
            assert!(env.directory.starts_with(data.canonicalize().unwrap()));
            f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: Some(env.id.clone()) }).unwrap();
            let input = execution_tests::reserve(f, id);
            let registry = ToolRegistry::new();
            let grants = crate::work::coding_tools::assemble(&rt, &input, &project).unwrap();
            let start = execution_tests::claim(f, &registry, input, grants);
            let context = execution_tests::deliver(f, &start).await;
            let root = start.scope.handle();
            Self { env, registry, root, _held: (start, context) }
        }

        async fn shell(&self, id: &str, command: &str) -> crate::tools::types::ToolResult {
            use crate::tools::types::ToolInvocationContext;
            let h = &self.root;
            let inv = ToolInvocationContext::new(h.scope(), h.features()).with_execution(Some(h.clone())).with_run(h.run().clone()).with_invocation_id(id);
            self.registry.execution_snapshot(h).execute("shell", &json!({"command": command}), &inv).await
        }
    }

    /// A coding Work's worktree lies in the daemon's data root, which its shell is
    /// otherwise kept out of: the shell opens the worktree, so Git and writes work
    /// there, while the rest of the data root can be neither read nor listed.
    #[cfg(feature = "feature-shell")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_coding_shell_works_in_its_worktree_and_reaches_nothing_else_of_the_data_root() {
        let mut f = Fixture::new();
        let round = ShellRound::open(&mut f).await;
        let worked = round.shell("work", "cd . && realpath . && git status --porcelain && printf changed > value.txt && git diff --stat").await;
        assert!(worked.success, "{:?}", worked.error);
        assert_eq!(worked.output["success"], true, "{}", worked.output);
        assert!(worked.output["stdout"].as_str().unwrap().contains("value.txt | 2 +-"), "{}", worked.output);
        assert_eq!(fs::read_to_string(round.env.directory.join("value.txt")).unwrap(), "changed");
        for (id, denied) in [("config", "cat ../../config.json"), ("list", "ls .."), ("data", "ls ../..")] {
            let output = round.shell(id, denied).await.output;
            assert_eq!(output["success"], false, "{denied}: {output}");
            assert!(output["stderr"].as_str().unwrap().contains("Operation not permitted"), "{denied}: {output}");
        }
    }

    /// Without a working sandbox-exec a coding Work runs nothing, its shell or
    /// MiuMiu's own Git on its repository: creating one is refused, granted a
    /// shell or not, before anything is stored.
    #[cfg(feature = "feature-shell")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_coding_work_runs_nothing_without_process_confinement() {
        use crate::tools::sandbox::Sandbox;
        let mut f = Fixture::new();
        let unconfined = crate::tools::confinement::ProcessPolicy::probe("/nonexistent/sandbox-exec".into(), Vec::new()).await;
        let sandbox = Sandbox::protecting(f.dir.path().to_owned(), Default::default(), &[], &[], unconfined).unwrap();
        f.work = WorkRuntime::with_options(
            f.runtime.clone(), f.db.clone(), "local-user", WorkBudget::default(),
            sandbox, f.dir.path().join("work-environments"), Some(crate::features::standard_snapshot()),
        ).unwrap();
        let rt = runtime(&f);
        let r = repo(&f);
        for shell in [true, false] {
            let mut request = create_request(&f);
            request.spec.directories.clear();
            request.spec.coding = Some(CodingProject { repository: r.clone(), base: "HEAD".into(), shell });
            let error = rt.create(crate::features::standard_snapshot(), request).unwrap_err();
            assert!(error.to_string().contains("process confinement unavailable"), "shell {shell}: {error}");
        }
        assert!(rt.store.list(None, 10).unwrap().items.is_empty());
    }

    /// MiuMiu scans a coding Work's checkout with Git after each of its effects,
    /// and Git runs what the checkout configures: a nested repository's clean
    /// filter, which the configuration check of the checkout itself never sees.
    /// The shell writes one; the Git that runs it is as confined as that shell,
    /// so the filter runs but reads neither the data root nor the daemon's
    /// environment. A filter in the checkout's own configuration is refused
    /// before Git runs.
    #[cfg(feature = "feature-shell")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn git_runs_what_a_checkout_configures_only_as_confined_as_its_shell() {
        // SAFETY: test-only; the variable is unique to this test.
        unsafe { std::env::set_var("MIUMIU_TEST_GIT_SECRET", "env-secret") };
        let git = "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1; git -c user.name=t -c user.email=t@t -c core.hooksPath=/dev/null";
        let filter = |out: &Path, config: &Path| {
            format!("sh -c 'echo ran >> {0}; cat {1} >> {0} 2>&1; echo \"[\\$MIUMIU_TEST_GIT_SECRET]\" >> {0}; cat'", out.display(), config.display())
        };
        for nested in [true, false] {
            let mut f = Fixture::new();
            let round = ShellRound::open(&mut f).await;
            let out = f.dir.path().join("filtered");
            let filter = filter(&out, &f.dir.path().join("data/config.json"));
            let command = if nested {
                format!("{git} init -q sub && cd sub && {git} config filter.x.clean \"{filter}\" && echo '* filter=x' > .gitattributes && echo s > s.txt && {git} add . && {git} commit -qm s && touch s.txt && cd .. && {git} add sub && rm {}", out.display())
            } else {
                format!("{git} config filter.x.clean \"{filter}\" && echo '* filter=x' > .gitattributes")
            };
            let result = round.shell("filter", &command).await;
            let filtered = fs::read_to_string(&out).unwrap_or_default();
            assert!(!filtered.contains("api-key") && !filtered.contains("env-secret"), "{filtered}");
            if nested {
                // The shell's own Git ran the filter too, but removed what it
                // wrote; the scan after the shell ran it, then refused the
                // nested repository as no file of the checkout.
                assert!(filtered.starts_with("ran\n") && filtered.contains("Operation not permitted") && filtered.contains("[]"), "{filtered}");
                assert_eq!(result.error.as_deref(), Some("expected regular file"));
            } else {
                assert!(filtered.is_empty(), "{filtered}");
                assert!(result.error.unwrap().contains("unsupported executable Git configuration: filter.x.clean"));
            }
        }
    }

    /// A coding Work round runs at auto-accept-edits when its spec names no
    /// mode, sees its own shell and runs it in its worktree without asking:
    /// granting ExecuteShell is the owner's standing consent (O1), and every
    /// other tool the round holds runs without asking at that mode too.
    #[cfg(feature = "feature-shell")]
    #[tokio::test]
    async fn a_round_runs_its_own_shell_on_its_grant_without_asking() {
        use miumiu_contracts::permission::RuntimeMode;
        let f = Fixture::new();
        let rt = runtime(&f);
        let r = repo(&f);
        let mut request = create_request(&f);
        request.spec.directories.clear();
        request.spec.coding = Some(CodingProject { repository: r.clone(), base: "HEAD".into(), shell: true });
        let id = rt.create(crate::features::standard_snapshot(), request).unwrap().work_id;
        let project = CodingProject::from_resources(&rt.store.spec(id, 1).unwrap().definition.mandate.resources).unwrap().clone();
        let env = rt.prepare_environment(id, &project).unwrap();
        f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: Some(env.id.clone()) }).unwrap();
        let input = super::execution_tests::reserve(&f, id);
        let grants = crate::work::tools::assemble(&rt, &input, &f.view(id).spec.definition).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let start = super::execution_tests::claim(&f, &registry, input.clone(), grants);
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("run-it", "shell", json!({"command": "printf ran > ran.txt"})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("ran it"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let ledger = super::execution_tests::ledger(&f);
        let sessions = super::execution_tests::sessions(&f, &rt, context, registry, ledger.clone(), model).await;
        let _ = tokio::time::timeout(Duration::from_secs(30), sessions.run_work(start)).await.expect("the shell runs without waiting for the owner");

        assert_eq!(fs::read_to_string(env.directory.join("ran.txt")).unwrap(), "ran");
        let attempt = ledger.current(&input.run.run_id).unwrap().unwrap();
        let unattended = miumiu_contracts::permission::EffectiveMode { runtime: RuntimeMode::AutoAcceptEdits, interaction: Default::default(), requested: None, fallback: false };
        assert_eq!(attempt.scope.mode, unattended);
        assert!(attempt.approvals.is_empty(), "{:?}", attempt.approvals);
    }

    /// A coding Work round at approval-required asks before its project
    /// edit, and the approval waits no longer than the Work's active time
    /// left: the clock runs while it waits.
    #[tokio::test]
    async fn a_rounds_approval_waits_only_while_the_work_may_stay_active() {
        use crate::harness::ledger::{ApprovalPhase, ControlAction, ControlCommand};
        use miumiu_contracts::permission::{ApprovalDecision, RuntimeMode};
        let f = Fixture::new();
        let rt = runtime(&f);
        let r = repo(&f);
        let mut request = create_request(&f);
        request.spec.directories.clear();
        request.spec.coding = Some(CodingProject { repository: r.clone(), base: "HEAD".into(), shell: false });
        request.spec.harness.runtime_mode = Some(RuntimeMode::ApprovalRequired);
        let active = 10 * 60 * 1000;
        request.spec.budget.max_active_ms = Some(active);
        let id = rt.create(crate::features::standard_snapshot(), request).unwrap().work_id;
        let project = CodingProject::from_resources(&rt.store.spec(id, 1).unwrap().definition.mandate.resources).unwrap().clone();
        let env = rt.prepare_environment(id, &project).unwrap();
        f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: Some(env.id.clone()) }).unwrap();
        let input = super::execution_tests::reserve(&f, id);
        let grants = crate::work::tools::assemble(&rt, &input, &f.view(id).spec.definition).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let claimed_by = chrono::Utc::now().timestamp_millis();
        let start = super::execution_tests::claim(&f, &registry, input.clone(), grants);
        let edit = json!({"path": "value.txt", "content": "changed\n"});
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("edit-it", "project_write", edit), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("left it"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let ledger = super::execution_tests::ledger(&f);
        let sessions = super::execution_tests::sessions(&f, &rt, context, registry, ledger.clone(), model).await;
        let decline = async {
            let (attempt, pending) = loop {
                if let Some(attempt) = ledger.current(&input.run.run_id).unwrap() {
                    if let Some(pending) = attempt.approvals.iter().find(|a| a.phase == ApprovalPhase::Pending).cloned() {
                        break (attempt, pending);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            let asked_by = chrono::Utc::now().timestamp_millis();
            let action = ControlAction::Decide { approval_id: pending.approval_id.clone(), action_digest: pending.action_digest, decision: ApprovalDecision::Decline };
            let command = ControlCommand { command_id: "decline-edit".into(), control_revision: attempt.control_revision, action };
            sessions.harness().control(&attempt.key, &command).await.unwrap();
            (pending.expires_at_ms, asked_by)
        };
        let both = async { tokio::join!(Box::pin(sessions.run_work(start)), decline) };
        let (_, (expires, asked_by)) = tokio::time::timeout(Duration::from_secs(30), both).await.expect("the round goes on once declined");

        let active = active as i64;
        assert!((claimed_by + active - 1_000..=asked_by + active).contains(&expires), "{expires} is not when the Work's active time runs out");
        assert_eq!(fs::read_to_string(env.directory.join("value.txt")).unwrap(), "source\n", "a declined edit never runs");
    }

    /// One round of a Work on a host that grants Work's orchestration, ready
    /// to run: a coding Work over a fresh repository when `coding` is its
    /// shell grant, else a research Work. Its spec asks for `harness`, its
    /// round holds `work_graph` and `extra`, and every model call reaches
    /// `model`.
    #[cfg(feature = "feature-work-graph")]
    struct GraphRound {
        worktree: Option<PathBuf>,
        input: crate::runtime::execution::ExecutionInput,
        ledger: crate::harness::ledger::AttemptLedger,
        sessions: Arc<crate::runtime::chat_runtime::SessionRuntime>,
        start: crate::work::execution::WorkExecutionStart,
    }

    #[cfg(feature = "feature-work-graph")]
    async fn graph_round(
        f: &mut Fixture,
        coding: Option<bool>,
        harness: miumiu_contracts::harness::HarnessSelection,
        extra: Vec<crate::runtime::execution::ExecutionTool>,
        model: MockModel,
    ) -> GraphRound {
        let rt = graph_host(f, model.clone());
        let id = rt.create(crate::features::standard_snapshot(), graph_request(f, coding, harness)).unwrap().work_id;
        graph_round_of(f, id, extra, model).await
    }

    /// Makes `f`'s Work runtime one on a host that grants Work's
    /// orchestration, its graphs' model calls reaching `model`.
    #[cfg(feature = "feature-work-graph")]
    fn graph_host(f: &mut Fixture, model: MockModel) -> Arc<WorkRuntime> {
        let sandbox = crate::tools::sandbox::Sandbox::new(f.dir.path().to_owned(), Default::default()).unwrap();
        let environments = sandbox.root().join(".test-work-environments");
        f.work = WorkRuntime::with_options(
            f.runtime.clone(), f.db.clone(), "local-user", WorkBudget::default(),
            sandbox, environments, Some(crate::features::standard_snapshot()),
        ).unwrap();
        let rt = runtime(f);
        // A Work gets its orchestration only from a host with graph services.
        rt.install_graph_services(super::execution_tests::router(model), Default::default());
        rt
    }

    /// The request for a graph round's Work (`graph_round`).
    #[cfg(feature = "feature-work-graph")]
    fn graph_request(f: &Fixture, coding: Option<bool>, harness: miumiu_contracts::harness::HarnessSelection) -> WorkCreateRequest {
        let mut request = create_request(f);
        if let Some(shell) = coding {
            request.spec.directories.clear();
            request.spec.coding = Some(CodingProject { repository: repo(f), base: "HEAD".into(), shell });
        }
        request.spec.harness = harness;
        request
    }

    /// The first round of the Work `id`, on the host `graph_host` made.
    #[cfg(feature = "feature-work-graph")]
    async fn graph_round_of(
        f: &mut Fixture,
        id: WorkId,
        extra: Vec<crate::runtime::execution::ExecutionTool>,
        model: MockModel,
    ) -> GraphRound {
        let rt = runtime(f);
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let resources = &rt.store.spec(id, 1).unwrap().definition.mandate.resources;
        let env = CodingProject::from_resources(resources).map(|project| rt.prepare_environment(id, &project.clone()).unwrap());
        let environment_id = env.as_ref().map(|env| env.id.clone());
        f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id }).unwrap();
        let input = super::execution_tests::reserve(f, id);
        let mut grants = crate::work::tools::assemble(&rt, &input, &f.view(id).spec.definition).unwrap();
        assert!(grants.iter().any(|g| g.tool.name == "work_graph"), "the round holds work_graph");
        grants.extend(extra);
        let start = super::execution_tests::claim(f, &registry, input.clone(), grants);
        let ledger = super::execution_tests::ledger(f);
        let sessions = super::execution_tests::sessions(f, &rt, context, registry.clone(), ledger.clone(), model).await;
        GraphRound { worktree: env.map(|env| env.directory.clone()), input, ledger, sessions, start }
    }

    /// What a daemon stopped while a graph round's step waited for its
    /// owner leaves for its next start (`stop_while_a_step_waits`).
    #[cfg(feature = "feature-work-graph")]
    struct Stopped {
        /// The step's approval, as the round's attempt asked for it.
        asked: crate::harness::ledger::Approval,
        /// The ledger of the next start, recovered.
        ledger: crate::harness::ledger::AttemptLedger,
        /// The stopped daemon's sessions, kept until the test ends.
        _sessions: Arc<crate::runtime::chat_runtime::SessionRuntime>,
    }

    /// Runs `round` until its graph's edit step waits for its owner's
    /// approval at the round's attempt, records the step's intent there when
    /// `passed_gate` (as the gate records it before the edit runs) and each
    /// of `also` as an intent of the attempt's own, and stops the daemon
    /// there: the round's future goes, and with it the task that drives its
    /// graph. Then recovers the stores as the next start does before Work
    /// starts, graph recovery included.
    #[cfg(feature = "feature-work-graph")]
    async fn stop_while_a_step_waits(f: &Fixture, round: GraphRound, passed_gate: bool, also: &[&str]) -> Stopped {
        use crate::harness::ledger::ApprovalPhase;
        use crate::runtime::graph::{GraphEngine, GraphStore, RuntimeGraphExecutor};
        let GraphRound { input, ledger, sessions, start, .. } = round;
        let mut running = Box::pin(sessions.run_work(start));
        let (attempt, asked) = loop {
            tokio::select! {
                _ = &mut running => panic!("the round waits for its owner"),
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            let Some(attempt) = ledger.current(&input.run.run_id).unwrap() else { continue };
            if let Some(pending) = attempt.approvals.iter().find(|a| a.phase == ApprovalPhase::Pending).cloned() {
                break (attempt, pending);
            }
        };
        if passed_gate {
            ledger.action_started(&attempt.key, &asked.approval_id, &asked.action_digest, None).unwrap();
        }
        for action in also {
            ledger.action_started(&attempt.key, action, &asked.action_digest, None).unwrap();
        }
        drop(running);
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let (ledger, runs) = (super::execution_tests::ledger(f), RunEngine::new(f.runtime.clone()));
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        crate::composition::bundle::recover_executions(&ledger, &runs, &context).await.unwrap();
        let executor = RuntimeGraphExecutor::new(
            Arc::new(ToolRegistry::new()), super::execution_tests::router(MockModel::default()), crate::features::FeatureScopeId::GLOBAL,
            Arc::new(crate::features::standard_snapshot()), String::new(), Default::default(),
        );
        let calls = crate::runtime::agent_call::CallRecords { ledger: &ledger, runs: &runs };
        GraphEngine::new(GraphStore::new(f.runtime.clone()), Arc::new(executor)).recover_incomplete(&calls).await.unwrap();
        Stopped { asked, ledger, _sessions: sessions }
    }

    /// Starts Work's driver over `ledger` as the daemon's start does once
    /// the stores recovered, `graph_recovered` when graph recovery ran too,
    /// with every round's model call reaching `model`.
    #[cfg(feature = "feature-work-graph")]
    async fn restart_driver<M>(f: &Fixture, graph_recovered: bool, ledger: &crate::harness::ledger::AttemptLedger, model: M) -> Arc<WorkDriver>
    where
        M: ModelClient + Clone + 'static,
    {
        let rt = runtime(f);
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let sessions = super::execution_tests::sessions(f, &rt, context, registry.clone(), ledger.clone(), model).await;
        let runs = Arc::new(RunEngine::new(f.runtime.clone()));
        let harness = sessions.harness().clone();
        WorkDriver::start_with_limits(1, graph_recovered, rt, runs, sessions, registry, harness).await.unwrap()
    }

    /// A model whose calls each wait until the test lets them through.
    #[cfg(feature = "feature-work-graph")]
    fn gated(inner: MockModel) -> GateModel {
        GateModel {
            inner, entered: Default::default(), release: Arc::new(tokio::sync::Semaphore::new(0)),
            active: Default::default(), calls: Default::default(),
        }
    }

    /// The record of the round of the Work `id` whose run is `run`.
    #[cfg(feature = "feature-work-graph")]
    fn graph_round_record(rt: &WorkRuntime, id: WorkId, run: &str) -> ExecutionRound {
        rt.store.require(&crate::work::store::round_key(id, run)).unwrap()
    }

    /// Lets `model`'s waiting calls through, then stops `driver`.
    #[cfg(feature = "feature-work-graph")]
    async fn release_and_stop(model: &GateModel, driver: &WorkDriver) {
        model.release.add_permits(8);
        driver.stop(Duration::from_secs(5)).await.unwrap();
    }

    /// The model turns of a round that runs `steps` as a Work graph and then
    /// answers.
    #[cfg(feature = "feature-work-graph")]
    fn graph_turns(tools: &[&str], steps: serde_json::Value) -> MockModel {
        MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("plan-it", "work_graph", json!({"request": {"tools": tools, "steps": steps}})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("ran the graph"), MockStreamEvent::final_response_with_default_usage()],
        ])
    }

    /// A Work graph's tool leaf passes the gate of the round's attempt, and
    /// what it did is recorded there: at the unattended default
    /// (auto-accept-edits) the leaf's project edit runs without asking, its
    /// intent and receipt go on the round's attempt, and the attempt ends
    /// with no action left open.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_graph_leaf_records_its_effect_on_the_rounds_attempt() {
        let mut f = Fixture::new();
        let edit = json!([{"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        let model = graph_turns(&["project_write"], edit);
        let round = graph_round(&mut f, Some(false), Default::default(), vec![], model).await;
        let _ = tokio::time::timeout(Duration::from_secs(30), round.sessions.run_work(round.start)).await.expect("the leaf runs without waiting for the owner");

        assert_eq!(fs::read_to_string(round.worktree.as_ref().unwrap().join("value.txt")).unwrap(), "changed\n");
        let attempt = round.ledger.current(&round.input.run.run_id).unwrap().unwrap();
        assert!(attempt.approvals.is_empty() && attempt.pending_actions.is_empty(), "{:?} {:?}", attempt.approvals, attempt.pending_actions);
        let leaf = attempt.recent_effects.iter().find(|e| e.action_id.starts_with("leaf/")).expect("the leaf's receipt is on the round's attempt");
        assert_eq!(leaf.outcome, "succeeded");
    }

    /// Runs `round` while its owner answers the first approval its attempt
    /// asks for with `decision`; returns that approval as the attempt ended
    /// with it, and the round's attempt.
    #[cfg(feature = "feature-work-graph")]
    async fn decide_first(round: GraphRound, decision: miumiu_contracts::permission::ApprovalDecision) -> (crate::harness::ledger::Approval, crate::harness::ledger::AttemptRecord) {
        use crate::harness::ledger::{ApprovalPhase, ControlAction, ControlCommand};
        let GraphRound { input, ledger, sessions, start, .. } = round;
        let run_id = input.run.run_id.clone();
        let answer = async {
            let (attempt, pending) = loop {
                if let Some(attempt) = ledger.current(&run_id).unwrap() {
                    if let Some(pending) = attempt.approvals.iter().find(|a| a.phase == ApprovalPhase::Pending).cloned() {
                        break (attempt, pending);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            let action = ControlAction::Decide { approval_id: pending.approval_id.clone(), action_digest: pending.action_digest, decision };
            let command = ControlCommand { command_id: "answer-leaf".into(), control_revision: attempt.control_revision, action };
            sessions.harness().control(&attempt.key, &command).await.unwrap();
            pending.approval_id
        };
        let both = async { tokio::join!(Box::pin(sessions.run_work(start)), answer) };
        let (_, asked) = tokio::time::timeout(Duration::from_secs(30), both).await.expect("the round goes on once its owner answers");
        let attempt = ledger.current(&run_id).unwrap().unwrap();
        let approval = attempt.approvals.iter().find(|a| a.approval_id == asked).unwrap().clone();
        (approval, attempt)
    }

    /// The status of the one graph a round ran.
    #[cfg(feature = "feature-work-graph")]
    fn child_status(f: &Fixture, input: &crate::runtime::execution::ExecutionInput) -> crate::runtime::graph::model::GraphRunStatus {
        let binding = input.run.work.unwrap();
        let children = crate::runtime::graph::GraphStore::new(f.runtime.clone()).work_children(binding.work_id, binding.cycle_no).unwrap();
        assert_eq!(children.len(), 1);
        children[0].status
    }

    /// A Work round sees its whole grant whatever its mode, so a round at
    /// approval-required may run a Work graph; the graph's tool leaf then
    /// asks its owner at the round's attempt before it runs. Declined, the
    /// edit never runs and its node fails; accepted, it runs, with its
    /// intent and receipt on the round's attempt. (Its shell would not ask:
    /// granting it is standing consent, O1.)
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_graph_leaf_asks_its_owner_at_the_rounds_attempt() {
        use crate::harness::ledger::ApprovalPhase;
        use crate::runtime::graph::model::GraphRunStatus;
        use miumiu_contracts::permission::{ApprovalDecision, RequestKind, RuntimeMode};
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let edit = json!([{"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        for (decision, phase, status, content) in [
            (ApprovalDecision::Decline, ApprovalPhase::Denied, GraphRunStatus::Failed, "source\n"),
            (ApprovalDecision::Accept, ApprovalPhase::Released, GraphRunStatus::Completed, "changed\n"),
        ] {
            let mut f = Fixture::new();
            let round = graph_round(&mut f, Some(false), ask.clone(), vec![], graph_turns(&["project_write"], edit.clone())).await;
            let (worktree, input) = (round.worktree.clone().unwrap(), round.input.clone());
            let (approval, attempt) = decide_first(round, decision).await;

            assert!(approval.approval_id.starts_with("leaf/"), "{approval:?}");
            assert!(approval.subject.starts_with("project_write:"), "{approval:?}");
            assert_eq!((approval.kind, approval.phase), (RequestKind::FileChange, phase), "{decision:?}");
            assert_eq!(fs::read_to_string(worktree.join("value.txt")).unwrap(), content, "{decision:?}");
            assert_eq!(child_status(&f, &input), status, "{decision:?}");
            assert!(attempt.pending_actions.is_empty(), "{:?}", attempt.pending_actions);
            let receipt = attempt.recent_effects.iter().find(|e| e.action_id == approval.approval_id);
            assert_eq!(receipt.map(|e| e.outcome.as_str()), (decision == ApprovalDecision::Accept).then_some("succeeded"), "{decision:?}");
        }
    }

    /// A ready Work whose cycle holds only a graph that ended is not held at
    /// a restart: a graph that ended needs neither graph recovery nor a
    /// continuation to be driven on, so the start leaves the Work ready
    /// whether or not graph recovery ran, and its next round runs. (Before,
    /// any graph in the cycle sent such a Work to `EnvironmentChanged`, which
    /// nothing clears, or to `CheckpointUnproven` without graph recovery.)
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_ready_work_whose_only_graph_failed_runs_its_next_round_after_a_restart() {
        use crate::runtime::graph::{model::GraphRunStatus, GraphStore};
        let read = json!([{"tool": "project_read", "arguments": {"path": "missing.txt"}}]);
        for graph_recovered in [true, false] {
            let mut f = Fixture::new();
            // A round whose graph fails on a read, then answers in text
            // alone: it settles with no report, and the owner retries.
            let round = graph_round(&mut f, Some(false), Default::default(), vec![], graph_turns(&["project_read"], read.clone())).await;
            let (input, ledger) = (round.input.clone(), round.ledger.clone());
            let _ = tokio::time::timeout(Duration::from_secs(30), round.sessions.run_work(round.start)).await.expect("the round ends");
            let binding = input.run.work.unwrap();
            let id = binding.work_id;
            let rt = runtime(&f);
            rt.settle_round(&ledger, id).unwrap();
            assert_eq!(f.view(id).recovery, [RecoveryReason::MissingReport].into(), "graph_recovered: {graph_recovered}");
            super::command(&rt, &f, id, WorkUserAction::Retry);

            // What the start's check of a ready Work reads: its one graph
            // failed, it is bound, and nothing marks a write or continues it.
            let graphs = GraphStore::new(f.runtime.clone()).work_children(id, binding.cycle_no).unwrap();
            assert_eq!(graphs.iter().map(|g| g.status).collect::<Vec<_>>(), [GraphRunStatus::Failed]);
            let state = rt.store.work(id).unwrap();
            assert!(state.can_run() && state.binding() == Some(binding) && state.continuation.is_none(), "{state:?}");
            assert!(!rt.store.has_external_write(id, binding.cycle_no).unwrap());

            // The daemon starts again; the next round takes the Work's
            // instruction, which the first round left unprocessed.
            let model = MockModel::from_stream_turns([decision_turn(vec![1])]);
            let driver = restart_driver(&f, graph_recovered, &super::execution_tests::ledger(&f), model.clone()).await;
            let waiting = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
            assert!(waiting.recovery.is_empty(), "graph_recovered: {graph_recovered}: {:?}", waiting.recovery);
            assert_eq!(model.request_count(), 1, "the next round ran");
            driver.stop(Duration::from_secs(2)).await.unwrap();
        }
    }

    /// A Work graph's edit step that waited for its owner's approval when
    /// the daemon stopped never passed the gate of its round's attempt, so
    /// the round's attempt recorded no intent for it: at the next start the
    /// step ends as having made no effect and its graph fails, rather than
    /// waiting for the owner to say whether a step that never ran happened.
    /// The round's attempt, cut off in its `work_graph` call, is then
    /// settled from that graph at the same start: `recovery` reconciles it
    /// Interrupted and the call returns what the graph says, so the Work
    /// needs a Retry, as any round a restart cuts off does, not the owner's
    /// reconciliation, and after the Retry and another restart its next
    /// round runs. The same holds when the call's result was written before
    /// the cut (a start cut off after writing it, or a live call whose
    /// result came before its receipt). A step whose intent the attempt did
    /// record (as the gate records it before the edit runs) stays in doubt:
    /// its graph asks whether it happened, and the start posts that as the
    /// round's question, the leaf's doubt left to it; answered, the graph
    /// fails and the next round runs.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_graph_step_waiting_for_approval_at_a_restart_made_no_effect() {
        use crate::harness::ledger::{ApprovalPhase, AttemptPhase};
        use crate::runtime::graph::{model::{EffectReceiptStatus, GraphRunStatus, GraphSuspensionReason, NodeExecutionStatus}, GraphStore};
        use miumiu_contracts::permission::RuntimeMode;
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let edit = json!([{"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        for (passed_gate, planted) in [(false, false), (false, true), (true, false)] {
            let case = format!("passed_gate: {passed_gate}, planted: {planted}");
            let mut f = Fixture::new();
            let round = graph_round(&mut f, Some(false), ask.clone(), vec![], graph_turns(&["project_write"], edit.clone())).await;
            let (worktree, input) = (round.worktree.clone(), round.input.clone());
            let Stopped { asked: pending, ledger, .. } = stop_while_a_step_waits(&f, round, passed_gate, &[]).await;

            let store = GraphStore::new(f.runtime.clone());
            let binding = input.run.work.unwrap();
            let graph = store.work_children(binding.work_id, binding.cycle_no).unwrap().remove(0);
            let execution = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
            assert_eq!(format!("leaf/{}", execution.execution_id), pending.approval_id);
            let receipt = store.list_effects(&graph.run_id).unwrap().remove(0).value.status;
            let expected = if passed_gate {
                (GraphRunStatus::EffectUnknown, NodeExecutionStatus::EffectUnknown, EffectReceiptStatus::Unknown)
            } else {
                (GraphRunStatus::Failed, NodeExecutionStatus::Failed, EffectReceiptStatus::NotCommitted)
            };
            assert_eq!((graph.status, execution.status, receipt), expected, "{case}");
            if !passed_gate {
                assert_eq!(execution.error_code.as_deref(), Some("leaf_not_admitted"));
            }
            assert_eq!(fs::read_to_string(worktree.unwrap().join("value.txt")).unwrap(), "source\n");
            let id = binding.work_id;
            let rt = runtime(&f);
            let work_round = || graph_round_record(&rt, id, &input.run.run_id);
            let call = rt.round_receipts(&work_round()).unwrap().into_iter().find(|c| c.name == "work_graph").expect("the round's work_graph call").id;
            let round = ledger.current(&input.run.run_id).unwrap().unwrap();
            assert_eq!(round.phase, AttemptPhase::NeedsReconciliation, "the round's attempt was cut off in its work_graph call");
            assert!(round.pending_actions.contains(&call), "{:?}", round.pending_actions);
            if planted {
                let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
                context.record_call_result(&input.run.session_id, &input.run.run_id, &call, ToolOutcome::Succeeded, "{}".into(), None).await.unwrap();
            }

            // Work starts; a next round would wait at its model call.
            let model = gated(MockModel::from_stream_turns([decision_turn(vec![1])]));
            let driver = restart_driver(&f, true, &ledger, model.clone()).await;
            let settled = ledger.current(&input.run.run_id).unwrap().unwrap();
            assert_eq!(settled.phase, AttemptPhase::Interrupted, "{case}");
            let note = settled.report.as_ref().and_then(|r| r.reconciliation.as_ref()).expect("the attempt was reconciled");
            assert_eq!((note.actor.as_str(), note.resolved_actions.as_slice()), ("recovery", [call.clone()].as_slice()), "{case}");
            let asked = settled.approvals.iter().find(|a| a.approval_id == pending.approval_id).unwrap();
            assert_eq!(asked.phase, ApprovalPhase::Invalidated);
            let calls = rt.round_receipts(&work_round()).unwrap();
            assert_eq!(calls.iter().map(|c| (c.id.as_str(), c.outcome)).collect::<Vec<_>>(), [(call.as_str(), Some(ToolOutcome::Succeeded))], "{case}");
            let view = f.view(id);
            assert!(!view.recovery.contains(&RecoveryReason::UnknownEffects), "{case}: {:?}", view.recovery);

            if passed_gate {
                // The leaf's doubt is the graph's question, which the round asks.
                let leaf = settled.recent_effects.iter().find(|e| e.action_id == pending.approval_id).expect("the leaf's receipt");
                assert_eq!(leaf.outcome, serde_json::to_value(ToolOutcome::EffectUnknown).unwrap());
                assert_eq!((view.phase, view.recovery.len()), (WorkPhase::NeedsAnswer, 0), "{case}");
                let WorkQueryResult::Attention(asked) = rt.query(WorkQuery::Attention { work_id: id, after: view.attention.unwrap() - 1, limit: 1 }).unwrap() else { panic!() };
                let attention = &asked.items[0];
                let decision = crate::work::ChildDecision {
                    run_id: graph.run_id.clone(),
                    plan_revision: graph.active_plan_revision,
                    execution_id: execution.execution_id.clone(),
                    reason: GraphSuspensionReason::EffectUnknown,
                };
                assert_eq!((attention.child.as_ref(), attention.choices.as_slice()), (Some(&decision), ["确认已发生".to_string(), "确认未发生".to_string()].as_slice()));
                let answer = WorkUserAction::Answer { attention: attention.id, expected_attention_revision: attention.revision };
                rt.command(crate::features::standard_snapshot(), id, WorkCommandRequest { operation_id: OperationId::new(), expected_revision: f.view(id).revision, text: "确认未发生".into(), action: answer }).unwrap();
                let answered = store.get_run(&graph.run_id).unwrap().unwrap().value;
                let node = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
                let receipt = store.list_effects(&graph.run_id).unwrap().remove(0).value.status;
                assert_eq!((answered.status, node.error_code.as_deref(), receipt), (GraphRunStatus::Failed, Some("operator_reconciled"), EffectReceiptStatus::NotCommitted));
                tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.expect("the next round starts");
                assert!(f.view(id).recovery.is_empty(), "{:?}", f.view(id).recovery);
                release_and_stop(&model, &driver).await;
            } else {
                // A Retry, as for any round a restart cut off, then another
                // restart before the next round is reserved: the Work is
                // ready with only an ended graph, and its next round runs.
                // (A running driver would reserve the round at once, and
                // stopping it asks for a Resume, so the owner's commands go
                // to a daemon whose driver has stopped.)
                assert_eq!((view.phase, view.attention, view.active_run.as_deref()), (WorkPhase::NeedsRecovery, None, None), "{case}");
                assert_eq!(view.recovery, [RecoveryReason::Interrupted].into(), "{case}");
                release_and_stop(&model, &driver).await;
                rt.open_admission();
                super::command(&rt, &f, id, WorkUserAction::Retry);
                super::command(&rt, &f, id, WorkUserAction::Resume);
                let ready = rt.store.work(id).unwrap();
                assert!(ready.can_run(), "{ready:?}");
                let model = gated(MockModel::from_stream_turns([decision_turn(vec![1])]));
                let driver = restart_driver(&f, true, &ledger, model.clone()).await;
                tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.expect("the next round starts");
                assert!(f.view(id).recovery.is_empty(), "{case}: {:?}", f.view(id).recovery);
                release_and_stop(&model, &driver).await;
            }
        }
    }

    /// A round that resumed a Work graph and was cut off in that call by a
    /// restart is settled from the graph it resumed, which the call's
    /// recorded arguments name (a creating call's graph id would name a
    /// graph that does not exist): the resumed edit step waited for the
    /// owner's approval at the resuming round's attempt, so it made no
    /// effect and the graph failed, and that attempt is reconciled by
    /// `recovery`, its call returning the graph's state.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_resumed_graph_call_cut_off_by_a_restart_settles_from_the_graph_it_resumed() {
        use crate::harness::ledger::AttemptPhase;
        use crate::runtime::graph::{model::GraphRunStatus, GraphStore};
        use miumiu_contracts::permission::RuntimeMode;
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let mut f = Fixture::new();
        let steps = json!([{"approval": "go on?"}, {"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        let first = graph_round(&mut f, Some(false), ask, vec![], graph_turns(&["project_write"], steps)).await;
        let (input, ledger) = (first.input.clone(), first.ledger.clone());
        let _ = tokio::time::timeout(Duration::from_secs(30), first.sessions.run_work(first.start)).await.expect("the first round ends");
        let binding = input.run.work.unwrap();
        let id = binding.work_id;
        let store = GraphStore::new(f.runtime.clone());
        let graph = store.work_children(id, binding.cycle_no).unwrap().remove(0);
        assert_eq!(graph.status, GraphRunStatus::Suspended, "the graph waits for the owner's approval");

        // The owner approves the graph's step; the next round resumes the
        // graph, and its edit step waits for the owner at that round's attempt.
        let rt = runtime(&f);
        rt.settle_round(&ledger, id).unwrap();
        let waiting = f.view(id).attention.expect("the round asks the owner about the step");
        let WorkQueryResult::Attention(asked) = rt.query(WorkQuery::Attention { work_id: id, after: waiting - 1, limit: 1 }).unwrap() else { panic!() };
        let answer = WorkUserAction::Answer { attention: asked.items[0].id, expected_attention_revision: asked.items[0].revision };
        rt.command(crate::features::standard_snapshot(), id, WorkCommandRequest { operation_id: OperationId::new(), expected_revision: f.view(id).revision, text: "批准".into(), action: answer }).unwrap();
        let second = super::execution_tests::reserve(&f, id);
        let grants = crate::work::tools::assemble(&rt, &second, &f.view(id).spec.definition).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let start = super::execution_tests::claim(&f, &registry, second.clone(), grants);
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("resume-it", "work_graph", json!({"request": {"resume_child": graph.run_id}})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("resumed the graph"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let sessions = super::execution_tests::sessions(&f, &rt, context, registry, ledger.clone(), model).await;
        let round = GraphRound { worktree: None, input: second.clone(), ledger: ledger.clone(), sessions, start };
        let Stopped { ledger, .. } = stop_while_a_step_waits(&f, round, false, &[]).await;
        let call = rt.round_receipts(&graph_round_record(&rt, id, &second.run.run_id)).unwrap().into_iter().find(|c| c.name == "work_graph").unwrap().id;
        let cut = ledger.current(&second.run.run_id).unwrap().unwrap();
        assert_eq!((cut.phase, cut.pending_actions.as_slice()), (AttemptPhase::NeedsReconciliation, [call.clone()].as_slice()));
        let resumed = store.get_run(&graph.run_id).unwrap().unwrap().value;
        assert_eq!(resumed.status, GraphRunStatus::Failed, "the resumed step never passed its round's gate");
        assert_eq!(resumed.work_owner.as_ref().map(|o| &o.round.attempt), Some(&cut.key), "the resuming round's attempt drove the graph");

        let driver = restart_driver(&f, true, &ledger, MockModel::default()).await;
        let settled = ledger.current(&second.run.run_id).unwrap().unwrap();
        let note = settled.report.as_ref().and_then(|r| r.reconciliation.as_ref()).expect("the attempt was reconciled");
        assert_eq!((settled.phase, note.actor.as_str(), note.resolved_actions.as_slice()), (AttemptPhase::Interrupted, "recovery", [call.clone()].as_slice()));
        assert!(note.evidence.contains(&graph.run_id), "{}", note.evidence);
        let calls = rt.round_receipts(&graph_round_record(&rt, id, &second.run.run_id)).unwrap();
        assert_eq!(calls.iter().map(|c| (c.id.as_str(), c.outcome)).collect::<Vec<_>>(), [(call.as_str(), Some(ToolOutcome::Succeeded))]);
        assert_eq!(store.work_children(id, binding.cycle_no).unwrap().len(), 1, "the resuming call made no graph of its own");
        let view = f.view(id);
        assert_eq!((view.phase, view.recovery.clone()), (WorkPhase::NeedsRecovery, [RecoveryReason::Interrupted].into()));
        driver.stop(Duration::from_secs(5)).await.unwrap();
    }

    /// A round attempt cut off while it awaits an action that no graph of
    /// its Work graph calls carries stays with its owner: the start does not
    /// reconcile it, posts no question and writes no result for its call,
    /// though the call's graph alone could tell. Once the owner reconciles
    /// it, the round settles by the graph that call drove, which failed: the
    /// Work needs only a Retry, as any round a restart cut off does, and its
    /// next round runs.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_round_attempt_awaiting_an_action_no_graph_carries_stays_with_its_owner() {
        use crate::harness::ledger::AttemptPhase;
        use miumiu_contracts::permission::RuntimeMode;
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let edit = json!([{"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        let mut f = Fixture::new();
        let round = graph_round(&mut f, Some(false), ask, vec![], graph_turns(&["project_write"], edit)).await;
        let input = round.input.clone();
        let Stopped { ledger, .. } = stop_while_a_step_waits(&f, round, false, &["unrelated-call"]).await;
        let id = input.run.work.unwrap().work_id;
        let rt = runtime(&f);

        let model = gated(MockModel::from_stream_turns([decision_turn(vec![1])]));
        let driver = restart_driver(&f, true, &ledger, model.clone()).await;
        let cut = ledger.current(&input.run.run_id).unwrap().unwrap();
        assert_eq!(cut.phase, AttemptPhase::NeedsReconciliation);
        assert!(cut.pending_actions.iter().any(|a| a == "unrelated-call"), "{:?}", cut.pending_actions);
        let view = f.view(id);
        assert_eq!((view.attention, view.active_run.as_deref()), (None, Some(input.run.run_id.as_str())), "no question, and the round still runs");
        let calls = rt.round_receipts(&graph_round_record(&rt, id, &input.run.run_id)).unwrap();
        assert_eq!(calls.iter().map(|c| (c.name.as_str(), c.outcome)).collect::<Vec<_>>(), [("work_graph", None)]);

        reconcile_as_owner(&rt, &ledger, &cut).await;
        let settled = f.view(id);
        assert_eq!((settled.phase, settled.recovery.clone()), (WorkPhase::NeedsRecovery, [RecoveryReason::Interrupted].into()));
        super::command(&rt, &f, id, WorkUserAction::Retry);
        tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.expect("the next round starts");
        assert!(f.view(id).recovery.is_empty(), "{:?}", f.view(id).recovery);
        release_and_stop(&model, &driver).await;
    }

    /// A round cut off in a direct project write as well as in its Work
    /// graph call keeps unknown effects once its owner reconciles it: the
    /// graph explains its own call, but no graph carries the write, so the
    /// start leaves the round to its owner, and after the reconciliation a
    /// Retry does not clear the Work (a known limit: only Cancel does).
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_round_cut_off_in_a_direct_write_too_keeps_unknown_effects() {
        use crate::harness::ledger::AttemptPhase;
        use mmdb::context::HistoryKind;
        use miumiu_contracts::permission::RuntimeMode;
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let edit = json!([{"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        let mut f = Fixture::new();
        let round = graph_round(&mut f, Some(false), ask, vec![], graph_turns(&["project_write"], edit)).await;
        let input = round.input.clone();
        let Stopped { ledger, .. } = stop_while_a_step_waits(&f, round, false, &["edit-direct"]).await;
        let id = input.run.work.unwrap().work_id;
        let rt = runtime(&f);
        // The write's call is in the round's turn, as the round's own calls
        // are, its effect intent on the round's attempt.
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let run = RunEngine::new(f.runtime.clone()).get_run(&input.run.run_id).unwrap().unwrap().context();
        let started = crate::agent::types::AgentEvent::ToolStart {
            tool_name: "project_write".into(), tool_call_id: "edit-direct".into(), arguments: json!({"path": "value.txt", "content": "direct\n"}),
            effect_contract: crate::tools::types::ToolEffectContract::non_idempotent_write(),
        };
        let kind = HistoryKind::ToolCall { call_id: "edit-direct".into(), tool_name: "project_write".into(), message_id: None };
        context.append(&run, format!("{}:tool:edit-direct:call", run.run_id), kind, serde_json::to_value(&started).unwrap()).await.unwrap();
        let mut calls: Vec<_> = rt.round_receipts(&graph_round_record(&rt, id, &input.run.run_id)).unwrap().into_iter().map(|c| (c.name, c.outcome)).collect();
        calls.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(calls, [("project_write".to_string(), None), ("work_graph".to_string(), None)]);

        let driver = restart_driver(&f, true, &ledger, MockModel::default()).await;
        let cut = ledger.current(&input.run.run_id).unwrap().unwrap();
        assert_eq!(cut.phase, AttemptPhase::NeedsReconciliation, "a call no graph carries leaves the round to its owner");
        reconcile_as_owner(&rt, &ledger, &cut).await;
        assert!(f.view(id).recovery.contains(&RecoveryReason::UnknownEffects), "{:?}", f.view(id).recovery);
        super::command(&rt, &f, id, WorkUserAction::Retry);
        let after = f.view(id);
        assert_eq!(after.phase, WorkPhase::NeedsRecovery);
        assert!(after.recovery.contains(&RecoveryReason::UnknownEffects), "{:?}", after.recovery);
        driver.stop(Duration::from_secs(5)).await.unwrap();
    }

    /// A round cut off in its Work graph call keeps unknown effects once its
    /// owner reconciles it when its turn can no longer give the call's
    /// recorded arguments (a source of the call was purged): no graph can be
    /// judged by them, so the call stays unexplained, and the round settles
    /// rather than failing on the read, whether the owner's reconciliation
    /// settles it at once or the next start does.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_graph_call_whose_record_cannot_be_read_keeps_unknown_effects() {
        use crate::harness::ledger::{AttemptPhase, ControlAction, ControlCommand};
        use mmdb::{context::ContextAccess, Actor};
        use miumiu_contracts::permission::RuntimeMode;
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let edit = json!([{"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        for at_restart in [false, true] {
            let mut f = Fixture::new();
            let round = graph_round(&mut f, Some(false), ask.clone(), vec![], graph_turns(&["project_write"], edit.clone())).await;
            let input = round.input.clone();
            let Stopped { ledger, .. } = stop_while_a_step_waits(&f, round, false, &["unrelated-call"]).await;
            let id = input.run.work.unwrap().work_id;
            let rt = runtime(&f);
            let driver = restart_driver(&f, true, &ledger, MockModel::default()).await;
            let cut = ledger.current(&input.run.run_id).unwrap().unwrap();
            assert_eq!(cut.phase, AttemptPhase::NeedsReconciliation, "at_restart: {at_restart}");

            let call = rt.round_receipts(&graph_round_record(&rt, id, &input.run.run_id)).unwrap().into_iter().find(|c| c.name == "work_graph").unwrap().id;
            let store = f.db.context(ContextAccess::new("local-user", Actor::User)).unwrap();
            let (recorded, _) = store.tool_history(&input.run.session_id, &call).unwrap();
            let source = recorded.expect("the call is recorded").sources.first().cloned().expect("the call has a source");
            store.purge(OperationId::new(), source).unwrap();

            if at_restart {
                driver.stop(Duration::from_secs(5)).await.unwrap();
                let reconcile = ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "the round stopped".into(), actor: "owner".into() };
                ledger.control(&cut.key, &ControlCommand { command_id: "reconcile-round".into(), control_revision: cut.control_revision, action: reconcile }).unwrap();
                let driver = restart_driver(&f, true, &ledger, MockModel::default()).await;
                driver.stop(Duration::from_secs(5)).await.unwrap();
            } else {
                reconcile_as_owner(&rt, &ledger, &cut).await;
                driver.stop(Duration::from_secs(5)).await.unwrap();
            }
            let view = f.view(id);
            assert_eq!((view.phase, view.active_run.as_deref()), (WorkPhase::NeedsRecovery, None), "at_restart: {at_restart}");
            assert!(view.recovery.contains(&RecoveryReason::UnknownEffects), "at_restart: {at_restart}: {:?}", view.recovery);
        }
    }

    /// The owner reconciles the round attempt `cut` as failed, and the Work
    /// settles its round from that, as the owner's reconciliation does.
    #[cfg(feature = "feature-work-graph")]
    async fn reconcile_as_owner(rt: &WorkRuntime, ledger: &crate::harness::ledger::AttemptLedger, cut: &crate::harness::ledger::AttemptRecord) {
        use crate::harness::ledger::{AttemptPhase, ControlAction, ControlCommand};
        let reconcile = ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "the round stopped".into(), actor: "owner".into() };
        let command = ControlCommand { command_id: "reconcile-round".into(), control_revision: cut.control_revision, action: reconcile };
        ledger.control(&cut.key, &command).unwrap();
        let decided = ledger.current(&cut.key.run_id).unwrap().unwrap();
        rt.reconcile_attempt(ledger, &decided).await.unwrap();
    }

    /// A question the start posts, settling a round cut off in its Work
    /// graph call, reaches the Work's topic once the front intake is
    /// attached, as a question a settled slot posts does: the topic's
    /// pending attention names the Work.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_question_a_restart_settles_reaches_the_works_topic() {
        use crate::daemon::testing::human_turn_with_topic;
        use crate::work::intake::{IntakeAction, IntakeItem, IntakeOutcome, IntakeProposal, WorkIntake};
        use miumiu_contracts::permission::{EffectiveMode, InteractionMode, RuntimeMode};
        use miumiu_contracts::topic::TopicRouteSource;
        let mut f = Fixture::new();
        let edit = json!([{"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        let model = graph_turns(&["project_write"], edit);
        let rt = graph_host(&mut f, model.clone());
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let topics = crate::runtime::topic::TopicRegistry::new(f.runtime.shared_state());
        context.attach_topics(topics.clone());
        let topic = topics.create_topic("front", "Edit the value".into(), None, None, TopicRouteSource::ColdStart).unwrap();
        let intake = WorkIntake::new(rt.clone(), context.clone());
        // Created in the topic from a chat attempt that asks before edits,
        // so the Work's rounds ask too.
        let request = graph_request(&f, Some(false), Default::default());
        let repository = request.spec.coding.as_ref().unwrap().repository.clone();
        let human = human_turn_with_topic(&context, "front", Some(topic.topic_id), &format!("Change the value in `{}`", repository.display()), &crate::features::standard_snapshot(), crate::features::FeatureScopeId::GLOBAL).await;
        let item = IntakeItem {
            basis: "The human explicitly asked to change the value".into(),
            action: IntakeAction::Create { spec: request.spec, related_work: None, related_artifacts: vec![] },
            work_id: None,
            expected_revision: None,
        };
        let asking = EffectiveMode { runtime: RuntimeMode::ApprovalRequired, interaction: InteractionMode::Default, requested: Some(RuntimeMode::ApprovalRequired), fallback: false };
        let created = intake.submit_from(human.turn.user_turn().unwrap(), IntakeProposal { items: vec![item] }, Some(asking)).await.unwrap();
        let IntakeOutcome::Succeeded { receipt, .. } = &created[0] else { panic!("{created:?}") };
        let id = receipt.work_id;
        drop(human);

        let round = graph_round_of(&mut f, id, vec![], model).await;
        let Stopped { ledger, .. } = stop_while_a_step_waits(&f, round, true, &[]).await;
        let driver = restart_driver(&f, true, &ledger, MockModel::default()).await;
        assert_eq!(f.view(id).phase, WorkPhase::NeedsAnswer, "the start settled the round with the graph's question");
        let pending = || topics.get_topic("front", topic.topic_id).unwrap().unwrap().pending_attention;
        assert_eq!(pending(), None, "the start alone tells the topic nothing");
        driver.attach_intake(intake.clone()).await;
        let attention = pending().expect("the topic hears of the question");
        assert_eq!(attention.work_id, Some(id));
        assert!(attention.prompt.contains("效果未知"), "{}", attention.prompt);
        driver.stop(Duration::from_secs(5)).await.unwrap();
    }

    /// Runs `round`, whose delegated step's child call asks its owner, while
    /// the owner answers that first approval with `decision`; returns the
    /// approval as the child's attempt ended with it, and that attempt.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate"))]
    async fn decide_for_child(f: &Fixture, round: GraphRound, decision: miumiu_contracts::permission::ApprovalDecision) -> (crate::harness::ledger::Approval, crate::harness::ledger::AttemptRecord) {
        use crate::harness::ledger::{ControlAction, ControlCommand};
        let GraphRound { input, ledger, sessions, start, .. } = round;
        let answer = async {
            let pending = loop {
                if let Some(pending) = ledger.pending_approvals().unwrap().into_iter().next() {
                    break pending;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            assert_ne!(pending.key.run_id, input.run.run_id, "the child asks at its own attempt, not the round's");
            assert_eq!(f.runtime.root_session(&pending.session_id), input.run.session_id, "the owner answers it in the Work session");
            let attempt = ledger.current(&pending.key.run_id).unwrap().unwrap();
            let action = ControlAction::Decide { approval_id: pending.approval.approval_id.clone(), action_digest: pending.approval.action_digest.clone(), decision };
            let command = ControlCommand { command_id: "answer-step".into(), control_revision: attempt.control_revision, action };
            sessions.harness().control(&pending.key, &command).await.unwrap();
            (pending.key, pending.approval.approval_id)
        };
        let both = async { tokio::join!(Box::pin(sessions.run_work(start)), answer) };
        let (_, (child, asked)) = tokio::time::timeout(Duration::from_secs(30), both).await.expect("the round goes on once its owner answers");
        let round_attempt = ledger.current(&input.run.run_id).unwrap().unwrap();
        assert!(round_attempt.approvals.is_empty(), "{:?}", round_attempt.approvals);
        let attempt = ledger.current(&child.run_id).unwrap().unwrap();
        assert_eq!(attempt.scope.parent.as_ref(), Some(&round_attempt.key));
        let approval = attempt.approvals.iter().find(|a| a.approval_id == asked).unwrap().clone();
        (approval, attempt)
    }

    /// A step a round delegates is a child call of the round's attempt,
    /// within its mode: at approval-required its project edit asks the
    /// owner at the child's own attempt, which the owner answers in the
    /// Work session. Declined, the edit never runs; accepted, it runs. The
    /// child goes on either way and the step completes with its answer.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate"))]
    #[tokio::test]
    async fn a_delegated_step_asks_its_owner_at_its_own_attempt() {
        use crate::harness::ledger::{ApprovalPhase, AttemptPhase};
        use crate::runtime::graph::model::GraphRunStatus;
        use miumiu_contracts::permission::{ApprovalDecision, RequestKind, RuntimeMode};
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let delegate = json!({"request": {"task": "write changed into value.txt", "tools": ["project_write"]}});
        for (decision, phase, content) in [
            (ApprovalDecision::Decline, ApprovalPhase::Denied, "source\n"),
            (ApprovalDecision::Accept, ApprovalPhase::Released, "changed\n"),
        ] {
            let model = MockModel::from_stream_turns([
                vec![MockStreamEvent::tool_call("hand-off", "delegate", delegate.clone()), MockStreamEvent::final_response_with_default_usage()],
                vec![MockStreamEvent::tool_call("write-it", "project_write", json!({"path": "value.txt", "content": "changed\n"})), MockStreamEvent::final_response_with_default_usage()],
                vec![MockStreamEvent::text("the step is done"), MockStreamEvent::final_response_with_default_usage()],
                vec![MockStreamEvent::text("delegated"), MockStreamEvent::final_response_with_default_usage()],
            ]);
            let mut f = Fixture::new();
            let round = graph_round(&mut f, Some(false), ask.clone(), vec![], model.clone()).await;
            let (worktree, input) = (round.worktree.clone().unwrap(), round.input.clone());
            let (approval, attempt) = decide_for_child(&f, round, decision).await;

            assert!(approval.subject.starts_with("project_write:"), "{approval:?}");
            assert_eq!((approval.kind, approval.phase), (RequestKind::FileChange, phase), "{decision:?}");
            assert_eq!(fs::read_to_string(worktree.join("value.txt")).unwrap(), content, "{decision:?}");
            assert_eq!((attempt.phase, attempt.scope.mode.runtime), (AttemptPhase::Settled, RuntimeMode::ApprovalRequired), "{decision:?}");
            assert!(attempt.pending_actions.is_empty(), "{:?}", attempt.pending_actions);
            assert_eq!(child_status(&f, &input), GraphRunStatus::Completed, "{decision:?}");
            let delegated = model.requests().iter().filter(|r| r.system.as_deref().unwrap_or_default().contains("Complete this single delegated step")).count();
            assert_eq!(delegated, 2, "the child's model is asked again with the edit's result");
        }
    }

    /// A step a round delegates stops with the round's attempt, as a
    /// delegate's child stops with its parent. While the child waits for
    /// the owner to answer its project edit, the owner cancels the round's
    /// attempt, or pauses the Work, whose lease then stops the attempt: the
    /// child's attempt is cancelled and its request withdrawn, the edit
    /// never runs, the step fails, and the round ends cancelled with
    /// nothing left open, without waiting for the request to expire.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate"))]
    #[tokio::test]
    async fn a_delegated_step_stops_with_its_rounds_attempt() {
        use crate::harness::ledger::{ApprovalPhase, AttemptPhase, ControlAction, ControlCommand};
        use crate::runtime::graph::model::GraphRunStatus;
        use miumiu_contracts::permission::RuntimeMode;
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let delegate = json!({"request": {"task": "write changed into value.txt", "tools": ["project_write"]}});
        for pause_work in [false, true] {
            let model = MockModel::from_stream_turns([
                vec![MockStreamEvent::tool_call("hand-off", "delegate", delegate.clone()), MockStreamEvent::final_response_with_default_usage()],
                vec![MockStreamEvent::tool_call("write-it", "project_write", json!({"path": "value.txt", "content": "changed\n"})), MockStreamEvent::final_response_with_default_usage()],
            ]);
            let mut f = Fixture::new();
            let GraphRound { worktree, input, ledger, sessions, start } = graph_round(&mut f, Some(false), ask.clone(), vec![], model).await;
            let stop = async {
                let pending = loop {
                    if let Some(pending) = ledger.pending_approvals().unwrap().into_iter().next() {
                        break pending;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                };
                if pause_work {
                    f.command(input.run.work.unwrap().work_id, WorkUserAction::Pause).unwrap();
                } else {
                    let round = ledger.current(&input.run.run_id).unwrap().unwrap();
                    let command = ControlCommand { command_id: "stop-the-round".into(), control_revision: round.control_revision, action: ControlAction::Cancel };
                    sessions.harness().control(&round.key, &command).await.unwrap();
                }
                pending
            };
            let both = async { tokio::join!(Box::pin(sessions.run_work(start)), stop) };
            let (_, pending) = tokio::time::timeout(Duration::from_secs(30), both).await.expect("the round ends once it stops");

            let child = ledger.current(&pending.key.run_id).unwrap().unwrap();
            assert_eq!(child.phase, AttemptPhase::Cancelled, "pause_work: {pause_work}");
            let asked = child.approvals.iter().find(|a| a.approval_id == pending.approval.approval_id).unwrap();
            assert_eq!(asked.phase, ApprovalPhase::Invalidated, "pause_work: {pause_work}");
            assert!(child.pending_actions.is_empty(), "{:?}", child.pending_actions);
            assert_eq!(fs::read_to_string(worktree.unwrap().join("value.txt")).unwrap(), "source\n", "pause_work: {pause_work}");
            assert_eq!(child_status(&f, &input), GraphRunStatus::Failed, "pause_work: {pause_work}");
            let round = ledger.current(&input.run.run_id).unwrap().unwrap();
            assert_eq!(child.scope.parent.as_ref(), Some(&round.key));
            assert_eq!(round.phase, AttemptPhase::Cancelled, "pause_work: {pause_work}");
            assert!(round.pending_actions.is_empty(), "{:?}", round.pending_actions);
        }
    }

    /// A delegated step whose child completed an effect before it failed is
    /// in doubt: its project edit ran unasked (auto-accept-edits), then its
    /// next model step failed, so its node is effect-unknown and Work asks
    /// the owner whether the step happened, rather than failing the step as
    /// though nothing changed and leaving the round to delegate it again.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate"))]
    #[tokio::test]
    async fn a_delegated_step_that_failed_after_an_effect_is_in_doubt() {
        use crate::harness::ledger::AttemptPhase;
        use crate::runtime::graph::{model::{GraphRunStatus, NodeExecutionStatus}, GraphStore};
        let mut f = Fixture::new();
        let delegate = json!({"request": {"task": "write changed into value.txt", "tools": ["project_write"]}});
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("hand-off", "delegate", delegate), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::tool_call("write-it", "project_write", json!({"path": "value.txt", "content": "changed\n"})), MockStreamEvent::final_response_with_default_usage()],
            // The child's next step answers nothing, so it fails.
            vec![MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("the step is in doubt"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let round = graph_round(&mut f, Some(false), Default::default(), vec![], model).await;
        let (worktree, input, ledger) = (round.worktree.clone().unwrap(), round.input.clone(), round.ledger.clone());
        let _ = tokio::time::timeout(Duration::from_secs(30), round.sessions.run_work(round.start)).await.expect("the round ends");

        assert_eq!(fs::read_to_string(worktree.join("value.txt")).unwrap(), "changed\n");
        let binding = input.run.work.unwrap();
        let store = GraphStore::new(f.runtime.clone());
        let graph = store.work_children(binding.work_id, binding.cycle_no).unwrap().remove(0);
        let execution = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
        let child = ledger.current(&execution.child.clone().expect("the step made a call").run).unwrap().unwrap();
        assert_eq!((child.phase, child.completed_effects), (AttemptPhase::Failed, 1));
        assert_eq!((graph.status, execution.status, execution.error_code.as_deref()), (GraphRunStatus::EffectUnknown, NodeExecutionStatus::EffectUnknown, Some("child_failed")));
        assert_eq!(ledger.current(&input.run.run_id).unwrap().unwrap().phase, AttemptPhase::Settled);
        runtime(&f).settle_round(&ledger, binding.work_id).unwrap();
        assert!(f.view(binding.work_id).attention.is_some(), "Work asks the owner about the step");
    }

    /// An agent node that asks for plan and declares it only reads has no
    /// effect receipt, as any read node, yet its child completed an effect
    /// before it failed, so the node is in doubt and Work asks the owner
    /// about it. The owner's answer closes the node and fails the graph,
    /// with no receipt to settle, rather than being refused as no longer
    /// matching the attempt. No producer writes such a node yet (`delegate`
    /// declares a write), so a fixture tool makes the graph under the
    /// round's lease, and the round resumes it.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn the_owner_settles_a_read_only_agent_node_left_in_doubt() {
        use crate::runtime::agent_call::{AgentCallOutcome, CallStatus};
        use crate::runtime::execution::{ExecutionInput, ExecutionTool};
        use crate::runtime::graph::{executor::*, model::*, runtime_executor::child_node_output, GraphEngine, GraphRunRequest, GraphStore};
        use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
        /// A node's child call that failed after it completed one effect.
        struct FailedAfterAnEffect;
        #[async_trait::async_trait]
        impl GraphNodeExecutor for FailedAfterAnEffect {
            async fn execute(&self, request: NodeExecutionRequest) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
                let outcome = AgentCallOutcome {
                    session: request.session_id.clone(), run: format!("{}-call", request.execution_id), status: CallStatus::Failed,
                    text: Some("its next step failed".into()), spend: Default::default(), completed_effects: 1, refused: None,
                };
                child_node_output(Ok(outcome)).map(|output| NodeExecutionOutput { output, ..Default::default() })
            }
        }
        /// Makes the Work graph `reading-step` of one such node under the
        /// lease of the round that calls it, and runs it.
        struct MakeTheStep {
            store: GraphStore,
            input: Arc<std::sync::OnceLock<ExecutionInput>>,
        }
        #[async_trait::async_trait]
        impl ToolHandler for MakeTheStep {
            async fn execute(&self, _: &serde_json::Value, ctx: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
                let input = self.input.get().expect("the round's input");
                let at = ctx.attempt.as_ref().expect("the round's attempt");
                let owner = WorkGraphOwner {
                    tool_roles: Some(Default::default()), binding: input.run.work.unwrap(), root_run_id: input.run.run_id.clone(),
                    invocation_id: ctx.invocation_id.clone().unwrap(), tools: Default::default(), mode: crate::work::WorkOrchestration::Graph,
                    spec_revision: input.spec_revision, control_revision: input.control_revision, environment_id: input.environment_id.clone(),
                    request_digest: "the step".into(), round: RoundAttempt { attempt: at.attempt.key.clone(), mode: at.attempt.grant.mode },
                };
                let lease = ctx.execution.as_ref().expect("the round's lease").child("reading-step", &Default::default())?;
                let engine = GraphEngine::new(self.store.clone(), Arc::new(FailedAfterAnEffect)).with_work(owner, lease);
                let node = json!({"nodeId": "read", "kind": "agent", "prompt": "look it up", "effectClass": "readOnly", "selection": {"interactionMode": "plan"}});
                let graph = serde_json::from_value(json!({"graphId": "reading", "entryNodeId": "read", "terminalNodeIds": ["read"], "nodes": [node]}))?;
                let mut request = GraphRunRequest::new(&input.run.session_id, graph, json!({}));
                request.run_id = Some("reading-step".into());
                engine.create_run(request).await?;
                let run = engine.drive_work("reading-step").await?;
                Ok(json!({"status": run.status}))
            }
        }
        let mut f = Fixture::new();
        let store = GraphStore::new(f.runtime.clone());
        let input = Arc::new(std::sync::OnceLock::new());
        let make = Tool {
            name: "make_reading_step".into(), description: "make the reading step".into(), input_schema: json!({"type": "object"}),
            output_schema: json!({}), feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).unwrap(),
            effect: ToolEffectContract::read_only(), distillable: false,
            handler: Arc::new(MakeTheStep { store: store.clone(), input: input.clone() }),
        };
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("make-it", "make_reading_step", json!({})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::tool_call("resume-it", "work_graph", json!({"request": {"resume_child": "reading-step"}})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("the step is in doubt"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let GraphRound { input: round, ledger, sessions, start, .. } = graph_round(&mut f, None, Default::default(), vec![ExecutionTool::read_only(make).unwrap()], model).await;
        input.set(round.clone()).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(30), sessions.run_work(start)).await.expect("the round ends");

        let execution = store.list_node_executions("reading-step").unwrap().remove(0).value;
        let waiting = store.get_run("reading-step").unwrap().unwrap().value;
        assert_eq!((waiting.status, execution.status, execution.error_code.as_deref()), (GraphRunStatus::EffectUnknown, NodeExecutionStatus::EffectUnknown, Some("child_failed")));
        assert_eq!(execution.effect_key, None, "a read node has no effect key");
        assert!(store.list_effects("reading-step").unwrap().is_empty(), "a read node has no receipt");
        // The round resumed the graph and settles asking the owner about the
        // step, who answers that it did not happen.
        let (rt, id) = (runtime(&f), round.run.work.unwrap().work_id);
        rt.settle_round(&ledger, id).unwrap();
        let asking = f.view(id).attention.expect("Work asks the owner about the step");
        let WorkQueryResult::Attention(asked) = rt.query(WorkQuery::Attention { work_id: id, after: asking - 1, limit: 1 }).unwrap() else { panic!() };
        let answer = WorkUserAction::Answer { attention: asked.items[0].id, expected_attention_revision: asked.items[0].revision };
        rt.command(crate::features::standard_snapshot(), id, WorkCommandRequest { operation_id: OperationId::new(), expected_revision: f.view(id).revision, text: "确认未发生".into(), action: answer }).unwrap();

        let closed = store.get_run("reading-step").unwrap().unwrap().value;
        let execution = store.list_node_executions("reading-step").unwrap().remove(0).value;
        assert_eq!((closed.status, execution.status, execution.error_code.as_deref()), (GraphRunStatus::Failed, NodeExecutionStatus::Interrupted, Some("operator_reconciled")));
        assert!(store.list_effects("reading-step").unwrap().is_empty());
        assert_eq!(f.view(id).attention, None, "the owner's answer settled the question");
    }

    /// A step a round delegates holds the owner's standing consent to the
    /// Work's own shell (O1), as the round does: at approval-required the
    /// shell it runs in the worktree does not ask.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_delegated_step_runs_its_works_shell_unasked() {
        use crate::harness::ledger::AttemptPhase;
        use crate::runtime::graph::{model::GraphRunStatus, GraphStore};
        use miumiu_contracts::permission::RuntimeMode;
        let mut f = Fixture::new();
        let ask = miumiu_contracts::harness::HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("hand-off", "delegate", json!({"request": {"task": "record that it ran", "tools": ["shell"]}})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::tool_call("run-it", "shell", json!({"command": "printf ran > ran.txt"})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("it ran"), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("delegated"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let round = graph_round(&mut f, Some(true), ask, vec![], model).await;
        let (worktree, input, ledger) = (round.worktree.clone().unwrap(), round.input.clone(), round.ledger.clone());
        let _ = tokio::time::timeout(Duration::from_secs(30), round.sessions.run_work(round.start)).await.expect("the shell runs without waiting for the owner");

        assert_eq!(fs::read_to_string(worktree.join("ran.txt")).unwrap(), "ran");
        assert_eq!(child_status(&f, &input), GraphRunStatus::Completed);
        let binding = input.run.work.unwrap();
        let store = GraphStore::new(f.runtime.clone());
        let graph = store.work_children(binding.work_id, binding.cycle_no).unwrap().remove(0);
        let execution = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
        let child = ledger.current(&execution.child.expect("the step made a call").run).unwrap().unwrap();
        assert_eq!((child.phase, child.scope.mode.runtime), (AttemptPhase::Settled, RuntimeMode::ApprovalRequired));
        assert!(child.approvals.is_empty(), "{:?}", child.approvals);
    }

    /// A Work graph a round leaves waiting goes on in a later round that
    /// resumes it (`resume_child`), under that round's attempt: its owner
    /// records the attempt that drove the step it ran next, at no wider a
    /// mode than the rounds before, while naming the round that made it.
    #[cfg(feature = "feature-work-graph")]
    #[tokio::test]
    async fn a_work_graph_resumed_in_a_later_round_runs_under_that_rounds_attempt() {
        use crate::runtime::graph::{model::{GraphRunStatus, RoundAttempt}, GraphStore};
        let mut f = Fixture::new();
        let steps = json!([{"approval": "go on?"}, {"tool": "project_write", "arguments": {"path": "value.txt", "content": "changed\n"}}]);
        let round = graph_round(&mut f, Some(false), Default::default(), vec![], graph_turns(&["project_write"], steps)).await;
        let (worktree, first, ledger) = (round.worktree.clone().unwrap(), round.input.clone(), round.ledger.clone());
        let _ = tokio::time::timeout(Duration::from_secs(30), round.sessions.run_work(round.start)).await.expect("the first round ends");
        let binding = first.run.work.unwrap();
        let store = GraphStore::new(f.runtime.clone());
        let graph = store.work_children(binding.work_id, binding.cycle_no).unwrap().remove(0);
        assert_eq!(graph.status, GraphRunStatus::Suspended, "the graph waits for the owner's approval");
        let first_attempt = ledger.current(&first.run.run_id).unwrap().unwrap();

        // The round settles asking the owner about the step; the owner
        // approves it, and a later round resumes the graph.
        let rt = runtime(&f);
        let id = binding.work_id;
        rt.settle_round(&ledger, id).unwrap();
        let waiting = f.view(id).attention.expect("the round asks the owner about the step");
        let WorkQueryResult::Attention(asked) = rt.query(WorkQuery::Attention { work_id: id, after: waiting - 1, limit: 1 }).unwrap() else { panic!() };
        let answer = WorkUserAction::Answer { attention: asked.items[0].id, expected_attention_revision: asked.items[0].revision };
        rt.command(crate::features::standard_snapshot(), id, WorkCommandRequest { operation_id: OperationId::new(), expected_revision: f.view(id).revision, text: "批准".into(), action: answer }).unwrap();
        let second = super::execution_tests::reserve(&f, id);
        let grants = crate::work::tools::assemble(&rt, &second, &f.view(id).spec.definition).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let start = super::execution_tests::claim(&f, &registry, second.clone(), grants);
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("resume-it", "work_graph", json!({"request": {"resume_child": graph.run_id}})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("resumed the graph"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let sessions = super::execution_tests::sessions(&f, &rt, context, registry, ledger.clone(), model).await;
        let _ = tokio::time::timeout(Duration::from_secs(30), sessions.run_work(start)).await.expect("the second round ends");

        assert_eq!(fs::read_to_string(worktree.join("value.txt")).unwrap(), "changed\n");
        let resumed = store.get_run(&graph.run_id).unwrap().unwrap().value;
        assert_eq!(resumed.status, GraphRunStatus::Completed);
        let second_attempt = ledger.current(&second.run.run_id).unwrap().unwrap();
        assert_ne!(first_attempt.key, second_attempt.key);
        let owner = resumed.work_owner.unwrap();
        assert_eq!(owner.round, RoundAttempt { attempt: second_attempt.key, mode: second_attempt.scope.mode });
        assert_eq!(owner.root_run_id, first.run.run_id, "the graph still names the round that made it");
    }

    /// A delegated step left in doubt (its shell timed out) holds its
    /// Work's checkout, as any attempt in doubt does, and its node is
    /// effect-unknown, so Work asks the owner whether the step happened,
    /// saying that answering also closes the step's attempt. Answering does
    /// close it (O11): before the next round opens, the driver reconciles it
    /// `Interrupted` by `work`, on the owner's answer, which frees the
    /// checkout, and the next round runs. Either answer does it; an attempt
    /// the owner reconciled before answering keeps the owner's record.
    /// (Before, H-line step 20 kept the two checks apart: the next round was
    /// refused with `workspace_busy`, naming the child, until the owner
    /// reconciled the child too.)
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn answering_a_delegated_step_in_doubt_releases_its_checkout() {
        use crate::harness::ledger::{AttemptPhase, ControlAction, ControlCommand};
        use crate::runtime::graph::{model::{EffectReceiptStatus, GraphRunStatus, NodeExecutionStatus}, GraphStore};
        use crate::runtime::run::RunStatus;
        for (answer, reconcile_first) in [("确认未发生", false), ("确认已发生", false), ("确认未发生", true)] {
            let case = format!("{answer}, reconcile_first: {reconcile_first}");
            let mut f = Fixture::new();
            let sandbox = crate::tools::sandbox::Sandbox::new(f.dir.path().to_owned(), Default::default()).unwrap();
            let environments = sandbox.root().join(".test-work-environments");
            f.work = WorkRuntime::with_options(f.runtime.clone(), f.db.clone(), "local-user", WorkBudget::default(), sandbox, environments, Some(crate::features::standard_snapshot())).unwrap();
            let rt = runtime(&f);
            let model = MockModel::from_stream_turns([
                vec![MockStreamEvent::tool_call("hand-off", "delegate", json!({"request": {"task": "wait it out", "tools": ["shell"]}})), MockStreamEvent::final_response_with_default_usage()],
                vec![MockStreamEvent::tool_call("wait-it", "shell", json!({"command": "sleep 5", "timeoutSecs": 1})), MockStreamEvent::final_response_with_default_usage()],
                vec![MockStreamEvent::text("the step is in doubt"), MockStreamEvent::final_response_with_default_usage()],
            ]);
            let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
            let registry = Arc::new(ToolRegistry::new());
            rt.install_graph_services(super::execution_tests::router(model.clone()), Default::default());
            let mut request = create_request(&f);
            request.spec.directories.clear();
            request.spec.coding = Some(CodingProject { repository: repo(&f), base: "HEAD".into(), shell: true });
            let id = rt.create(crate::features::standard_snapshot(), request).unwrap().work_id;
            let project = CodingProject::from_resources(&rt.store.spec(id, 1).unwrap().definition.mandate.resources).unwrap().clone();
            let env = rt.prepare_environment(id, &project).unwrap();
            f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: Some(env.id.clone()) }).unwrap();
            let runs = crate::runtime::run::RunEngine::new(f.runtime.clone());
            let first = super::execution_tests::reserve(&f, id);
            let grants = crate::work::tools::assemble(&rt, &first, &f.view(id).spec.definition).unwrap();
            let start = f.work.claim_execution(&runs, &registry, first.clone(), grants, Some(&env)).unwrap().unwrap();
            let ledger = super::execution_tests::ledger(&f);
            // These sessions bind the step's agent call, which binds once, so
            // they stay alive with the test.
            let sessions = super::execution_tests::sessions(&f, &rt, context.clone(), registry.clone(), ledger.clone(), model).await;
            tokio::time::timeout(Duration::from_secs(30), sessions.run_work(start)).await.expect("the first round ends").unwrap();

            let binding = first.run.work.unwrap();
            let store = GraphStore::new(f.runtime.clone());
            let graph = store.work_children(binding.work_id, binding.cycle_no).unwrap().remove(0);
            let execution = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
            assert_eq!((graph.status, execution.status, execution.error_code.as_deref()), (GraphRunStatus::EffectUnknown, NodeExecutionStatus::EffectUnknown, Some("child_effect_unknown")));
            let call = execution.child.clone().expect("the step made a call");
            let child = ledger.current(&call.run).unwrap().unwrap();
            assert_eq!((child.phase, child.scope.workspace.as_deref()), (AttemptPhase::NeedsReconciliation, Some(env.directory.canonicalize().unwrap().as_path())));
            assert_eq!(child.pending_actions.len(), 1, "the step's attempt awaits its shell: {:?}", child.pending_actions);
            assert_eq!(ledger.current(&first.run.run_id).unwrap().unwrap().phase, AttemptPhase::Settled);
            // The round settles asking the owner about the step.
            rt.settle_round(&ledger, id).unwrap();
            let waiting = f.view(id).attention.expect("Work asks the owner about the step");
            let WorkQueryResult::Attention(asked) = rt.query(WorkQuery::Attention { work_id: id, after: waiting - 1, limit: 1 }).unwrap() else { panic!() };
            let asked = asked.items[0].clone();
            assert!(asked.question.contains("这一步的尝试若还在等核对，回答也会了结它"), "{}", asked.question);
            if reconcile_first {
                let action = ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "the wait changed nothing".into(), actor: "owner".into() };
                let command = ControlCommand { command_id: "reconcile-step".into(), control_revision: child.control_revision, action };
                sessions.harness().control(&child.key, &command).await.unwrap();
            }

            // The driver runs while the Work waits for the answer; the owner
            // answers, and the next round takes the Work's instruction and
            // the answer, and asks a question of its own.
            let model = MockModel::from_stream_turns([decision_turn(vec![1, 2])]);
            let driver = start_driver(&f, &rt, context.clone(), Arc::new(RunEngine::new(f.runtime.clone())), registry.clone(), 1, model.clone()).await;
            let reply = WorkUserAction::Answer { attention: asked.id, expected_attention_revision: asked.revision };
            rt.command(crate::features::standard_snapshot(), id, WorkCommandRequest { operation_id: OperationId::new(), expected_revision: f.view(id).revision, text: answer.into(), action: reply }).unwrap();
            let next = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
            assert!(next.recovery.is_empty(), "{case}: {:?}", next.recovery);
            assert_eq!(model.request_count(), 1, "{case}: the next round ran");
            let rounds: Page<ExecutionRound> = rt.store.page(&format!("work/{id}/round/"), None, 8).unwrap();
            let second = rounds.items.iter().find(|r| r.run_id != first.run.run_id).expect("the next round's record").run_id.clone();
            assert_eq!(ledger.current(&second).unwrap().unwrap().phase, AttemptPhase::Settled, "{case}");

            // The answer closed the node, and the step's attempt too, unless
            // the owner had reconciled it first.
            let closed = store.get_run(&graph.run_id).unwrap().unwrap().value;
            let node = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
            let receipt = store.list_effects(&graph.run_id).unwrap().remove(0).value.status;
            let occurred = answer == "确认已发生";
            let expected = if occurred { EffectReceiptStatus::Committed } else { EffectReceiptStatus::NotCommitted };
            assert_eq!((closed.status, node.error_code.as_deref(), receipt), (GraphRunStatus::Failed, Some("operator_reconciled"), expected), "{case}");
            let released = ledger.current(&call.run).unwrap().unwrap();
            let note = released.report.as_ref().and_then(|r| r.reconciliation.as_ref()).expect("the step's attempt was reconciled");
            if reconcile_first {
                assert_eq!((released.phase, note.actor.as_str()), (AttemptPhase::Failed, "owner"), "{case}");
            } else {
                assert_eq!((released.phase, note.actor.as_str()), (AttemptPhase::Interrupted, "work"), "{case}");
                assert_eq!(note.resolved_actions, child.pending_actions, "{case}");
                let WorkQueryResult::Attention(answered) = rt.query(WorkQuery::Attention { work_id: id, after: asked.id - 1, limit: 1 }).unwrap() else { panic!() };
                let AttentionStatus::Answered { source, .. } = &answered.items[0].status else { panic!("{:?}", answered.items[0].status) };
                let said = if occurred { "occurred" } else { "did not occur" };
                for part in [format!("question {}", asked.id), source.record.id.to_string(), format!("step {} of graph {} {said}", execution.execution_id, graph.run_id)] {
                    assert!(note.evidence.contains(&part), "{case}: {part:?} in {}", note.evidence);
                }
            }
            assert_eq!(runs.get_run(&call.run).unwrap().unwrap().status, if reconcile_first { RunStatus::Failed } else { RunStatus::Interrupted }, "{case}");
            assert!(context.open_runs(&call.session).await.unwrap().is_empty(), "{case}: the step's turn is closed");
            driver.stop(Duration::from_secs(2)).await.unwrap();
        }
    }

    /// A delegated step whose shell ran when the daemon stopped is in doubt
    /// at the next start, and so is the round cut off in its `delegate`
    /// call. The start settles the round from the step's graph (F5): it
    /// asks whether the step happened. The owner answers, which closes the
    /// step's attempt too (actor `work`), and the next round runs: before
    /// F5 the start asked nothing, and before F6 the step's attempt held
    /// the checkout.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_delegated_step_cut_off_by_a_restart_is_released_once_answered() {
        use crate::harness::ledger::AttemptPhase;
        use crate::runtime::graph::{model::{GraphRunStatus, GraphSuspensionReason, NodeExecutionStatus}, GraphEngine, GraphStore, RuntimeGraphExecutor};
        let mut f = Fixture::new();
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("hand-off", "delegate", json!({"request": {"task": "wait it out", "tools": ["shell"]}})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::tool_call("wait-it", "shell", json!({"command": "sleep 5", "timeoutSecs": 30})), MockStreamEvent::final_response_with_default_usage()],
        ]);
        // A coding Work whose round runs in its checkout, as the driver
        // claims it, so the step's attempt holds the checkout.
        let rt = graph_host(&mut f, model.clone());
        let id = rt.create(crate::features::standard_snapshot(), graph_request(&f, Some(true), Default::default())).unwrap().work_id;
        let project = CodingProject::from_resources(&rt.store.spec(id, 1).unwrap().definition.mandate.resources).unwrap().clone();
        let env = rt.prepare_environment(id, &project).unwrap();
        f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: Some(env.id.clone()) }).unwrap();
        let input = super::execution_tests::reserve(&f, id);
        let grants = crate::work::tools::assemble(&rt, &input, &f.view(id).spec.definition).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let start = f.work.claim_execution(&RunEngine::new(f.runtime.clone()), &registry, input.clone(), grants, Some(&env)).unwrap().unwrap();
        let ledger = super::execution_tests::ledger(&f);
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let sessions = super::execution_tests::sessions(&f, &rt, context, registry, ledger.clone(), model).await;
        let binding = input.run.work.unwrap();
        let store = GraphStore::new(f.runtime.clone());

        // The daemon stops while the step's shell runs. It runs on a runtime
        // of its own, shut down there: its tasks, the step's call among
        // them, go without running on, as a stopped process's do (dropping
        // only the round's future would let the step's call, on a task of
        // its own, cancel its attempt).
        let daemon = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let running = daemon.spawn({
            let sessions = sessions.clone();
            async move { sessions.run_work(start).await }
        });
        let call = loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(!running.is_finished(), "the step's shell outlasts the test's wait");
            let Some(graph) = store.work_children(id, binding.cycle_no).unwrap().pop() else { continue };
            let Some(call) = store.list_node_executions(&graph.run_id).unwrap().pop().and_then(|e| e.value.child) else { continue };
            if ledger.current(&call.run).unwrap().is_some_and(|a| !a.pending_actions.is_empty()) {
                break call;
            }
        };
        daemon.shutdown_background();
        let stopped = tokio::time::timeout(Duration::from_secs(5), running).await.expect("the stopped daemon's round goes");
        assert!(stopped.is_err_and(|e| e.is_cancelled()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let child = ledger.current(&call.run).unwrap().unwrap();
        assert_eq!((child.phase, child.pending_actions.len()), (AttemptPhase::Running, 1), "the step's shell was running: {:?}", child.pending_actions);
        assert_eq!(child.scope.workspace.as_deref(), Some(env.directory.canonicalize().unwrap().as_path()), "the step's attempt holds the checkout");

        // The next start recovers the stores, graphs included, before Work.
        let (ledger, runs) = (super::execution_tests::ledger(&f), RunEngine::new(f.runtime.clone()));
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        crate::composition::bundle::recover_executions(&ledger, &runs, &context).await.unwrap();
        let executor = RuntimeGraphExecutor::new(
            Arc::new(ToolRegistry::new()), super::execution_tests::router(MockModel::default()), crate::features::FeatureScopeId::GLOBAL,
            Arc::new(crate::features::standard_snapshot()), String::new(), Default::default(),
        );
        let calls = crate::runtime::agent_call::CallRecords { ledger: &ledger, runs: &runs };
        GraphEngine::new(store.clone(), Arc::new(executor)).recover_incomplete(&calls).await.unwrap();
        let graph = store.work_children(id, binding.cycle_no).unwrap().remove(0);
        let execution = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
        assert_eq!((graph.status, execution.status), (GraphRunStatus::EffectUnknown, NodeExecutionStatus::EffectUnknown));
        assert_eq!(ledger.current(&call.run).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation, "the step's attempt is still in doubt");
        let round = ledger.current(&input.run.run_id).unwrap().unwrap();
        assert_eq!(round.phase, AttemptPhase::NeedsReconciliation, "the round's attempt was cut off in its delegate call");
        let delegated = rt.round_receipts(&graph_round_record(&rt, id, &input.run.run_id)).unwrap().into_iter().find(|c| c.name == "delegate").expect("the round's delegate call").id;
        assert_eq!(round.pending_actions, [delegated.clone()]);

        // Work starts: the round settles asking about the step.
        let model = gated(MockModel::from_stream_turns([decision_turn(vec![1, 2])]));
        let driver = restart_driver(&f, true, &ledger, model.clone()).await;
        let note = |run: &str| ledger.current(run).unwrap().unwrap().report.and_then(|r| r.reconciliation).map(|n| (n.actor, n.resolved_actions));
        assert_eq!(note(&input.run.run_id), Some(("recovery".into(), vec![delegated])));
        let view = f.view(id);
        assert_eq!((view.phase, view.recovery.len()), (WorkPhase::NeedsAnswer, 0), "{view:?}");
        let WorkQueryResult::Attention(asked) = rt.query(WorkQuery::Attention { work_id: id, after: view.attention.unwrap() - 1, limit: 1 }).unwrap() else { panic!() };
        let asked = &asked.items[0];
        let decision = crate::work::ChildDecision {
            run_id: graph.run_id.clone(),
            plan_revision: graph.active_plan_revision,
            execution_id: execution.execution_id.clone(),
            reason: GraphSuspensionReason::EffectUnknown,
        };
        assert_eq!(asked.child.as_ref(), Some(&decision));
        assert!(asked.question.contains("这一步的尝试若还在等核对，回答也会了结它"), "{}", asked.question);
        assert_eq!(ledger.current(&call.run).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation, "nothing closes the step before the answer");

        // The owner answers; the step's attempt is released, and the next
        // round starts.
        let reply = WorkUserAction::Answer { attention: asked.id, expected_attention_revision: asked.revision };
        rt.command(crate::features::standard_snapshot(), id, WorkCommandRequest { operation_id: OperationId::new(), expected_revision: f.view(id).revision, text: "确认未发生".into(), action: reply }).unwrap();
        tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.expect("the next round starts");
        let released = ledger.current(&call.run).unwrap().unwrap();
        assert_eq!(released.phase, AttemptPhase::Interrupted);
        assert_eq!(note(&call.run), Some(("work".into(), child.pending_actions.clone())));
        assert!(f.view(id).recovery.is_empty(), "{:?}", f.view(id).recovery);
        release_and_stop(&model, &driver).await;
        drop(sessions);
    }

    /// The model of a coding Work whose first round delegates a step that
    /// runs `sleep 5` in the Work's shell, long enough to be cut off, and
    /// whose later rounds take `next`.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    fn delegated_shell_turns(next: impl IntoIterator<Item = Vec<MockStreamEvent>>) -> MockModel {
        MockModel::from_stream_turns(delegating("sleep 5").into_iter().chain(next))
    }

    /// The model turns of a round that delegates a step, and of the step,
    /// which runs `command` in the Work's shell.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    fn delegating(command: &str) -> [Vec<MockStreamEvent>; 2] {
        [
            vec![MockStreamEvent::tool_call("hand-off", "delegate", json!({"request": {"task": "wait it out", "tools": ["shell"]}})), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::tool_call("wait-it", "shell", json!({"command": command, "timeoutSecs": 30})), MockStreamEvent::final_response_with_default_usage()],
        ]
    }

    /// How a delegated step's running shell is cut off
    /// (`cut_off_a_delegated_shell`).
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Cut {
        /// The owner pauses the Work.
        Pause,
        /// The daemon stops (`WorkDriver::stop`, as `miumiu service stop`
        /// does).
        Stop,
    }

    /// What a coding Work's first round leaves once its delegated step's
    /// shell was cut off (`cut_off_a_delegated_shell`).
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    struct CutOff {
        id: WorkId,
        driver: Arc<WorkDriver>,
        /// The driver's sessions, whose harness the step's agent call ran
        /// through (it binds once, so they stay alive with the test).
        sessions: Arc<crate::runtime::chat_runtime::SessionRuntime>,
        ledger: crate::harness::ledger::AttemptLedger,
        /// The step's agent call.
        call: miumiu_contracts::harness::ChildCall,
        /// The decision the step's graph waits for.
        decision: crate::work::ChildDecision,
    }

    /// `cut_off_work` over a new coding Work on a host whose graphs' model
    /// calls reach `inner` (`graph_host`).
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    async fn cut_off_a_delegated_shell<M>(f: &mut Fixture, inner: MockModel, model: M, cut: Cut) -> CutOff
    where
        M: ModelClient + Clone + 'static,
    {
        let rt = graph_host(f, inner);
        let id = rt.create(crate::features::standard_snapshot(), graph_request(f, Some(true), Default::default())).unwrap().work_id;
        cut_off_work(f, id, model, cut, None).await
    }

    /// Starts a driver over the coding Work `id` on `f`, whose rounds' model
    /// calls reach `model`, and once its first round's delegated step runs
    /// its shell (`delegated_shell_turns`), cuts it off by `cut`
    /// (`cut_the_running_step`, `started` as it says).
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    async fn cut_off_work<M>(f: &Fixture, id: WorkId, model: M, cut: Cut, started: Option<&str>) -> CutOff
    where
        M: ModelClient + Clone + 'static,
    {
        let rt = runtime(f);
        let (ledger, registry) = (super::execution_tests::ledger(f), Arc::new(ToolRegistry::new()));
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let sessions = super::execution_tests::sessions(f, &rt, context, registry.clone(), ledger.clone(), model).await;
        let runs = Arc::new(RunEngine::new(f.runtime.clone()));
        let driver = WorkDriver::start_with_limits(1, true, rt.clone(), runs, sessions.clone(), registry, sessions.harness().clone()).await.unwrap();
        let (call, decision) = cut_the_running_step(f, id, &driver, &ledger, cut, started).await;
        CutOff { id, driver, sessions, ledger, call, decision }
    }

    /// Once a delegated step of the Work `id`'s cycle runs its shell on
    /// `driver`, cuts it off by `cut`, and returns the step's agent call
    /// and the decision its graph waits for. The shell runs once the step's
    /// command wrote the file `started` names into the checkout; with none,
    /// once the Work marks its cycle as written outside its tools, just
    /// before the command starts (the shell's intent alone is recorded
    /// before the checks a stop fails with no effect), which only the
    /// cycle's first command can tell. Waits until the round settles and
    /// checks what it leaves: the stop ends the shell, so the step is in
    /// doubt; its attempt awaits reconciliation in the Work's checkout, its
    /// node and graph are effect-unknown, and the Work asks nothing.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    async fn cut_the_running_step(
        f: &Fixture,
        id: WorkId,
        driver: &WorkDriver,
        ledger: &crate::harness::ledger::AttemptLedger,
        cut: Cut,
        started: Option<&str>,
    ) -> (miumiu_contracts::harness::ChildCall, crate::work::ChildDecision) {
        use crate::harness::ledger::AttemptPhase;
        use crate::runtime::graph::{model::{GraphRunStatus, GraphSuspensionReason, NodeExecutionStatus}, GraphStore};
        let rt = runtime(f);
        let cycle = rt.store.work(id).unwrap().cycle_no;
        let store = GraphStore::new(f.runtime.clone());
        let child = |graph: &crate::runtime::graph::model::GraphRun| store.list_node_executions(&graph.run_id).unwrap().pop().and_then(|e| e.value.child);
        let running = async {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                // A step the owner answered for closed its graph.
                let open = store.work_children(id, cycle).unwrap().into_iter().filter(|g| !matches!(g.status, GraphRunStatus::Completed | GraphRunStatus::Failed | GraphRunStatus::Cancelled));
                let Some(call) = open.filter_map(|g| child(&g)).last() else { continue };
                let runs = match started {
                    Some(file) => rt.environment(id).unwrap().is_some_and(|env| env.directory.join(file).exists()),
                    None => rt.store.has_external_write(id, cycle).unwrap(),
                };
                if runs {
                    return call;
                }
            }
        };
        let call = tokio::time::timeout(Duration::from_secs(30), running).await.expect("the step's shell runs");
        let view = match cut {
            Cut::Pause => {
                f.command(id, WorkUserAction::Pause).unwrap();
                wait_for(f, id, WorkPhase::Paused).await
            }
            Cut::Stop => {
                driver.stop(Duration::from_secs(20)).await.unwrap();
                f.view(id)
            }
        };
        assert!(view.active_run.is_none(), "{cut:?}: the round settled: {view:?}");
        let expected: &[RecoveryReason] = if cut == Cut::Pause { &[] } else { &[RecoveryReason::AwaitingResume] };
        assert!(expected.iter().all(|r| view.recovery.contains(r)) && !view.recovery.contains(&RecoveryReason::UnknownEffects), "{cut:?}: {:?}", view.recovery);
        assert!(view.attention.is_none(), "{cut:?}: the Work asks nothing: {view:?}");
        let graph = store.work_children(id, cycle).unwrap().into_iter().find(|g| child(g).as_ref() == Some(&call)).expect("the step's graph");
        let execution = store.list_node_executions(&graph.run_id).unwrap().remove(0).value;
        assert_eq!((graph.status, execution.status, execution.child.as_ref()), (GraphRunStatus::EffectUnknown, NodeExecutionStatus::EffectUnknown, Some(&call)), "{cut:?}");
        let attempt = ledger.current(&call.run).unwrap().unwrap();
        assert_eq!((attempt.phase, attempt.pending_actions.len()), (AttemptPhase::NeedsReconciliation, 1), "{cut:?}: {:?}", attempt.pending_actions);
        let checkout = rt.environment(id).unwrap().expect("the Work's checkout").directory.canonicalize().unwrap();
        assert_eq!(attempt.scope.workspace.as_deref(), Some(checkout.as_path()), "{cut:?}: the step's attempt holds the checkout");
        let decision = crate::work::ChildDecision {
            run_id: graph.run_id.clone(),
            plan_revision: graph.active_plan_revision,
            execution_id: execution.execution_id.clone(),
            reason: GraphSuspensionReason::EffectUnknown,
        };
        (call, decision)
    }

    /// The ledger of the next start, which recovers the stores, graphs
    /// included, before Work starts.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    async fn next_start(f: &Fixture) -> crate::harness::ledger::AttemptLedger {
        use crate::runtime::graph::{GraphEngine, GraphStore, RuntimeGraphExecutor};
        let (ledger, runs) = (super::execution_tests::ledger(f), RunEngine::new(f.runtime.clone()));
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        crate::composition::bundle::recover_executions(&ledger, &runs, &context).await.unwrap();
        let executor = RuntimeGraphExecutor::new(
            Arc::new(ToolRegistry::new()), super::execution_tests::router(MockModel::default()), crate::features::FeatureScopeId::GLOBAL,
            Arc::new(crate::features::standard_snapshot()), String::new(), Default::default(),
        );
        let calls = crate::runtime::agent_call::CallRecords { ledger: &ledger, runs: &runs };
        GraphEngine::new(GraphStore::new(f.runtime.clone()), Arc::new(executor)).recover_incomplete(&calls).await.unwrap();
        ledger
    }

    /// The question `number` of the Work `id`.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    fn question(f: &Fixture, id: WorkId, number: u64) -> Attention {
        let WorkQueryResult::Attention(page) = runtime(f).query(WorkQuery::Attention { work_id: id, after: number - 1, limit: 1 }).unwrap() else { panic!() };
        page.items[0].clone()
    }

    /// The owner's command `action` to the Work `id`, saying `text`, as the
    /// daemon takes it (which wakes the driver).
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    fn owner_command(f: &Fixture, id: WorkId, action: WorkUserAction, text: &str) {
        let request = WorkCommandRequest { operation_id: OperationId::new(), expected_revision: f.view(id).revision, text: text.into(), action };
        runtime(f).command(crate::features::standard_snapshot(), id, request).unwrap();
    }

    /// The owner answers the question `asked` with `text`.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    fn answer(f: &Fixture, id: WorkId, asked: &Attention, text: &str) {
        owner_command(f, id, WorkUserAction::Answer { attention: asked.id, expected_attention_revision: asked.revision }, text);
    }

    /// Checks that the Work `id` asks, with no recovery pending, the
    /// question of the delegated step `held` cut off, and returns it.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    async fn asked_about_the_step(f: &Fixture, held: &CutOff) -> Attention {
        let view = wait_for(f, held.id, WorkPhase::NeedsAnswer).await;
        assert!(view.recovery.is_empty(), "{:?}", view.recovery);
        let asked = question(f, held.id, view.attention.unwrap());
        assert_eq!(asked.child.as_ref(), Some(&held.decision));
        assert_eq!(asked.choices, ["确认已发生", "确认未发生"]);
        assert!(asked.question.contains("这一步的尝试若还在等核对，回答也会了结它"), "{}", asked.question);
        let child = held.ledger.current(&held.call.run).unwrap().unwrap();
        assert_eq!(child.phase, crate::harness::ledger::AttemptPhase::NeedsReconciliation, "nothing closes the step before the answer");
        asked
    }

    /// Checks that the attempt of the delegated step `held` cut off was
    /// closed on the owner's answer: `Interrupted`, by `work`.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    fn released_by_work(held: &CutOff) {
        let released = held.ledger.current(&held.call.run).unwrap().unwrap();
        let note = released.report.as_ref().and_then(|r| r.reconciliation.as_ref()).expect("the step's attempt was reconciled");
        assert_eq!((released.phase, note.actor.as_str()), (crate::harness::ledger::AttemptPhase::Interrupted, "work"));
    }

    /// A coding Work's round delegates a step whose shell is running when
    /// the owner pauses the Work, or when the daemon stops normally
    /// (`WorkDriver::stop`) and starts again. The stop ends the shell, so
    /// the step is in doubt: its attempt awaits reconciliation, holding the
    /// checkout, and its graph waits for the owner's decision. The round's
    /// question about it is held, as any report of a round a pause or stop
    /// cut off is (`FinishRound`). Once the owner resumes the Work, the
    /// driver asks that question before any round opens; the owner answers,
    /// which closes the step's attempt (actor `work`), and the next round
    /// runs. Before, every round was refused (`workspace_busy`) before its
    /// model call, so its graph was never resumed and nothing asked.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_delegated_step_cut_off_by_a_pause_or_stop_is_asked_about_once_resumed() {
        for cut in [Cut::Pause, Cut::Stop] {
            let mut f = Fixture::new();
            // The round after the answer takes the Work's instruction and
            // the answer, and asks a question of its own.
            let model = delegated_shell_turns([decision_turn(vec![1, 2])]);
            let held = cut_off_a_delegated_shell(&mut f, model.clone(), model.clone(), cut).await;
            let id = held.id;
            let driver = match cut {
                Cut::Pause => held.driver.clone(),
                Cut::Stop => restart_driver(&f, true, &next_start(&f).await, model.clone()).await,
            };
            assert_eq!(model.request_count(), 2, "{cut:?}: the round and its step");

            owner_command(&f, id, WorkUserAction::Resume, "resume");
            let asked = asked_about_the_step(&f, &held).await;
            assert_eq!(model.request_count(), 2, "{cut:?}: asked before any round");

            // The owner answers; the step's attempt is released, and the next
            // round runs, asking nothing more about the step.
            answer(&f, id, &asked, "确认未发生");
            let next = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
            assert!(next.recovery.is_empty(), "{cut:?}: {:?}", next.recovery);
            assert_eq!(model.request_count(), 3, "{cut:?}: the next round ran");
            assert_eq!(question(&f, id, next.attention.unwrap()).child, None, "{cut:?}: the round's own question");
            released_by_work(&held);
            driver.stop(Duration::from_secs(5)).await.unwrap();
            drop(held);
        }
    }

    /// A revision supersedes the Work's question about a delegated step in
    /// doubt, but not the doubt: the graph still waits, and the step's
    /// attempt still holds the checkout. So before the next round the
    /// driver asks again, under the new revision, and the owner's answer
    /// closes the step's attempt; the next round then runs. Before, the
    /// round was refused (`workspace_busy`) and only the CLI could close
    /// the step's attempt.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_revision_before_the_answer_asks_about_the_step_again() {
        let mut f = Fixture::new();
        // The round after the answer takes the Work's instruction, the
        // revision's and the answer.
        let model = delegated_shell_turns([decision_turn(vec![1, 2, 3])]);
        let held = cut_off_a_delegated_shell(&mut f, model.clone(), model.clone(), Cut::Pause).await;
        let id = held.id;
        owner_command(&f, id, WorkUserAction::Resume, "resume");
        let first = asked_about_the_step(&f, &held).await;

        let mut spec = create_request(&f).spec;
        spec.directories.clear();
        spec.coding = Some(CodingProject { repository: f.dir.path().canonicalize().unwrap().join("sample"), base: "HEAD".into(), shell: true });
        spec.goal = "Compare the supplied source again".into();
        owner_command(&f, id, WorkUserAction::Revise { spec }, "revise the goal");
        assert_eq!(question(&f, id, first.id).status, AttentionStatus::Superseded);
        let again = asked_about_the_step(&f, &held).await;
        assert!(again.id > first.id && again.spec_revision > first.spec_revision, "{again:?}");
        assert_eq!(model.request_count(), 2, "asked again before any round");

        answer(&f, id, &again, "确认已发生");
        let next = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
        assert!(next.recovery.is_empty(), "{:?}", next.recovery);
        assert_eq!(model.request_count(), 3, "the next round ran");
        assert_eq!(question(&f, id, next.attention.unwrap()).child, None, "the round's own question");
        released_by_work(&held);
        held.driver.stop(Duration::from_secs(5)).await.unwrap();
    }

    /// The question the driver asks before a round reaches the Work's
    /// topic, as a question a settled slot posts does: the topic's pending
    /// attention names the Work.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_question_asked_before_a_round_reaches_the_works_topic() {
        use crate::daemon::testing::human_turn_with_topic;
        use crate::work::intake::{IntakeAction, IntakeItem, IntakeOutcome, IntakeProposal, WorkIntake};
        use miumiu_contracts::permission::{EffectiveMode, InteractionMode, RuntimeMode};
        use miumiu_contracts::topic::TopicRouteSource;
        let mut f = Fixture::new();
        let model = delegated_shell_turns([]);
        let rt = graph_host(&mut f, model.clone());
        let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
        let topics = crate::runtime::topic::TopicRegistry::new(f.runtime.shared_state());
        context.attach_topics(topics.clone());
        let topic = topics.create_topic("front", "Wait it out".into(), None, None, TopicRouteSource::ColdStart).unwrap();
        let intake = WorkIntake::new(rt.clone(), context.clone());
        // Created in the topic from a chat attempt that runs commands
        // unasked, the only one that may grant a Work its shell.
        let request = graph_request(&f, Some(true), Default::default());
        let repository = request.spec.coding.as_ref().unwrap().repository.clone();
        let human = human_turn_with_topic(&context, "front", Some(topic.topic_id), &format!("Wait it out in `{}`", repository.display()), &crate::features::standard_snapshot(), crate::features::FeatureScopeId::GLOBAL).await;
        let item = IntakeItem {
            basis: "The human explicitly asked to wait it out".into(),
            action: IntakeAction::Create { spec: request.spec, related_work: None, related_artifacts: vec![] },
            work_id: None,
            expected_revision: None,
        };
        let unasked = EffectiveMode { runtime: RuntimeMode::FullAccess, interaction: InteractionMode::Default, requested: Some(RuntimeMode::FullAccess), fallback: false };
        let created = intake.submit_from(human.turn.user_turn().unwrap(), IntakeProposal { items: vec![item] }, Some(unasked)).await.unwrap();
        let IntakeOutcome::Succeeded { receipt, .. } = &created[0] else { panic!("{created:?}") };
        let id = receipt.work_id;
        drop(human);

        let held = cut_off_work(&f, id, model, Cut::Pause, None).await;
        held.driver.attach_intake(intake.clone()).await;
        let pending = || topics.get_topic("front", topic.topic_id).unwrap().unwrap().pending_attention;
        assert_eq!(pending(), None, "the paused Work asks nothing");
        owner_command(&f, id, WorkUserAction::Resume, "resume");
        asked_about_the_step(&f, &held).await;
        let heard = async {
            loop {
                if let Some(attention) = pending() {
                    return attention;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let attention = tokio::time::timeout(Duration::from_secs(5), heard).await.expect("the topic hears of the question");
        assert_eq!(attention.work_id, Some(id));
        assert!(attention.prompt.contains("效果未知"), "{}", attention.prompt);
        held.driver.stop(Duration::from_secs(5)).await.unwrap();
    }

    /// The driver asks before a round only about a step whose own attempt
    /// still awaits reconciliation: once the owner reconciled the step's
    /// attempt before resuming the Work (in the Work's session, or with
    /// `miumiu harness … reconcile`), nothing holds the checkout, so the
    /// next round opens with no question asked, and the owner's record
    /// stands. The graph still waits for its decision; a round that resumes
    /// it asks, as it did before.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_step_whose_attempt_the_owner_settled_is_not_asked_about_before_the_round() {
        use crate::harness::ledger::{AttemptPhase, ControlAction, ControlCommand};
        let mut f = Fixture::new();
        let inner = delegated_shell_turns([]);
        let model = gated(inner.clone());
        model.release.add_permits(2);
        let held = cut_off_a_delegated_shell(&mut f, inner, model.clone(), Cut::Pause).await;
        let child = held.ledger.current(&held.call.run).unwrap().unwrap();
        let action = ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "the wait changed nothing".into(), actor: "owner".into() };
        let command = ControlCommand { command_id: "reconcile-step".into(), control_revision: child.control_revision, action };
        held.sessions.harness().control(&child.key, &command).await.unwrap();

        owner_command(&f, held.id, WorkUserAction::Resume, "resume");
        let next_round = async {
            while model.calls.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(15), next_round).await.expect("the next round opens");
        let view = f.view(held.id);
        assert!(view.attention.is_none() && view.recovery.is_empty(), "{view:?}");
        let settled = held.ledger.current(&held.call.run).unwrap().unwrap();
        let note = settled.report.as_ref().and_then(|r| r.reconciliation.as_ref()).expect("the owner's reconciliation");
        assert_eq!((settled.phase, note.actor.as_str()), (AttemptPhase::Failed, "owner"));
        release_and_stop(&model, &held.driver).await;
    }

    /// Asking about a delegated step in doubt and releasing its attempt
    /// once answered need no slot: while another Work's round holds the
    /// only one, the resumed Work is asked, and the owner's answer closes
    /// the step's attempt (actor `work`), with no round of its own. Before,
    /// a full set of slots kept the driver from looking at ready Works at
    /// all, so the question waited for a slot, and a restart meanwhile left
    /// the Work at `EnvironmentChanged`.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_step_in_doubt_is_asked_about_and_released_while_every_slot_runs() {
        use crate::harness::ledger::AttemptPhase;
        let mut f = Fixture::new();
        // The other Work's round asks a question of its own once let
        // through, and so does the next round of the Work in doubt.
        let inner = delegated_shell_turns([decision_turn(vec![1]), decision_turn(vec![1, 2])]);
        let model = gated(inner.clone());
        model.release.add_permits(2);
        let held = cut_off_a_delegated_shell(&mut f, inner, model.clone(), Cut::Pause).await;
        let id = held.id;
        // The driver runs one round at a time; the other Work's round takes
        // the slot and waits in its model call. It reads a directory apart
        // from the checkout, which the step's attempt holds.
        let mut request = create_request(&f);
        let apart = f.dir.path().canonicalize().unwrap().join("apart");
        fs::create_dir(&apart).unwrap();
        request.spec.directories = vec![apart];
        let other = runtime(&f).create(crate::features::standard_snapshot(), request).unwrap().work_id;
        let holds_the_slot = async {
            while model.calls.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(15), holds_the_slot).await.unwrap_or_else(|_| panic!("the other Work's round starts: {:?}", f.view(other)));
        assert!(f.view(other).active_run.is_some());

        owner_command(&f, id, WorkUserAction::Resume, "resume");
        let asked = asked_about_the_step(&f, &held).await;
        assert_eq!(model.calls.load(Ordering::SeqCst), 3, "asked with no round of its own");
        assert!(f.view(other).active_run.is_some(), "the other Work's round still holds the slot");

        answer(&f, id, &asked, "确认未发生");
        let released = async {
            while held.ledger.current(&held.call.run).unwrap().unwrap().phase == AttemptPhase::NeedsReconciliation {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(15), released).await.expect("the answer releases the step's attempt");
        released_by_work(&held);
        assert_eq!(model.calls.load(Ordering::SeqCst), 3, "released with no round of its own");
        assert!(f.view(other).active_run.is_some(), "the other Work's round still holds the slot");
        release_and_stop(&model, &held.driver).await;
    }

    /// A new coding Work on a host whose graphs' model calls reach `inner`
    /// (`graph_host`), whose repository ignores `*.mark` files: a step's
    /// command can mark that it runs without changing what the checkout
    /// holds.
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    fn coding_work_ignoring_marks(f: &mut Fixture, inner: MockModel) -> WorkId {
        let rt = graph_host(f, inner);
        let request = graph_request(f, Some(true), Default::default());
        let repository = request.spec.coding.as_ref().unwrap().repository.clone();
        fs::write(repository.join(".gitignore"), "*.mark\n").unwrap();
        git(&repository, &["add", ".gitignore"]);
        git(&repository, &["commit", "-qm", "ignore marks"]);
        rt.create(crate::features::standard_snapshot(), request).unwrap().work_id
    }

    /// Two delegated steps of one cycle in doubt, one after the other: a
    /// pause cuts off the first step's command, the driver asks about it
    /// once the owner resumes, and the answer releases its attempt; the
    /// next round runs and delegates a second step, whose command a pause
    /// cuts off too. Once resumed, the driver asks about the second step
    /// before any model call, the first step's graph and question in the
    /// same cycle notwithstanding, and the answer releases it; the next
    /// round runs. The commands write only ignored files, so the checkout
    /// stays as last confirmed (a tracked file written is another matter,
    /// the next test). Two steps are never in doubt at once on one
    /// checkout: a step in doubt ends its round, and its attempt holds the
    /// checkout against any other step's (`workspace_busy`).
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_second_step_in_doubt_in_a_cycle_is_asked_about_before_any_round() {
        let mut f = Fixture::new();
        // The round after the second answer takes the Work's instruction
        // and both answers, and asks a question of its own.
        let turns = delegating("touch first.mark && sleep 5").into_iter().chain(delegating("touch second.mark && sleep 5")).chain([decision_turn(vec![1, 2, 3])]);
        let model = MockModel::from_stream_turns(turns);
        let id = coding_work_ignoring_marks(&mut f, model.clone());
        let first = cut_off_work(&f, id, model.clone(), Cut::Pause, Some("first.mark")).await;
        owner_command(&f, id, WorkUserAction::Resume, "resume");
        let asked = asked_about_the_step(&f, &first).await;
        assert_eq!(model.request_count(), 2, "asked before any round");

        answer(&f, id, &asked, "确认未发生");
        let (call, decision) = cut_the_running_step(&f, id, &first.driver, &first.ledger, Cut::Pause, Some("second.mark")).await;
        released_by_work(&first);
        assert_ne!(call, first.call, "a second step");
        assert_eq!(model.request_count(), 4, "the next round and its step");
        let second = CutOff { id, driver: first.driver.clone(), sessions: first.sessions.clone(), ledger: first.ledger.clone(), call, decision };

        owner_command(&f, id, WorkUserAction::Resume, "resume");
        let again = asked_about_the_step(&f, &second).await;
        assert!(again.id > asked.id, "{again:?}");
        assert_eq!(model.request_count(), 4, "asked before any model call");

        answer(&f, id, &again, "确认已发生");
        let next = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
        assert!(next.recovery.is_empty(), "{:?}", next.recovery);
        assert_eq!(model.request_count(), 5, "the next round ran");
        assert_eq!(question(&f, id, next.attention.unwrap()).child, None, "the round's own question");
        released_by_work(&second);
        first.driver.stop(Duration::from_secs(5)).await.unwrap();
    }

    /// A known limit, pinned (G3 found it; unfixed): a pause cuts off a
    /// delegated step whose command wrote a tracked file, a change never
    /// confirmed (`confirm_effect` runs only once a command succeeds). The
    /// owner answers that the step happened, which releases its attempt,
    /// yet the next round fails before its model call, preparing a checkout
    /// that differs from its last confirmed version, and the Work waits at
    /// `EnvironmentChanged`, which only cancelling ends. Output the
    /// repository ignores does not count (the test before this one).
    #[cfg(all(feature = "feature-work-graph", feature = "feature-delegate", feature = "feature-shell"))]
    #[tokio::test]
    async fn a_step_cut_off_after_writing_a_tracked_file_leaves_its_work_at_environment_changed() {
        let mut f = Fixture::new();
        let model = MockModel::from_stream_turns(delegating("echo changed > value.txt && touch wrote.mark && sleep 5"));
        let id = coding_work_ignoring_marks(&mut f, model.clone());
        let held = cut_off_work(&f, id, model.clone(), Cut::Pause, Some("wrote.mark")).await;
        let checkout = runtime(&f).environment(id).unwrap().unwrap().directory;
        assert_eq!(fs::read_to_string(checkout.join("value.txt")).unwrap(), "changed\n", "the command wrote the tracked file");
        owner_command(&f, id, WorkUserAction::Resume, "resume");
        let asked = asked_about_the_step(&f, &held).await;

        answer(&f, id, &asked, "确认已发生");
        let view = wait_for(&f, id, WorkPhase::NeedsRecovery).await;
        assert!(view.recovery.contains(&RecoveryReason::EnvironmentChanged), "{:?}", view.recovery);
        released_by_work(&held);
        assert_eq!(model.request_count(), 2, "the next round failed before its model call");
        held.driver.stop(Duration::from_secs(5)).await.unwrap();
    }
}
