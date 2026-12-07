use super::*;
use crate::runtime::{context::ContextCoordinator, run::RunEngine};
use crate::tools::{registry::ToolRegistry, types::ToolOutcome};
use crate::work::{
    context::{SaveContent, WorkContext},
    driver::WorkDriver,
    ContentKind, ResearchSpec, WorkCommandRequest, WorkCreateRequest, WorkRuntime, WorkUserAction,
};
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use std::{path::PathBuf, sync::atomic::{AtomicUsize, Ordering}, time::Duration};

pub(super) fn features() -> FeatureSnapshot {
    crate::features::research_profile().snapshot().unwrap()
}
pub(super) fn runtime(f: &Fixture) -> Arc<WorkRuntime> {
    f.work_runtime()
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
    inner: MockCompletionModel,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
    active: Arc<std::sync::atomic::AtomicUsize>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}
struct ActiveCall(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for ActiveCall {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::SeqCst); }
}
impl rig_core::completion::CompletionModel for GateModel {
    type Response = rig_core::test_utils::MockResponse;
    type StreamingResponse = rig_core::test_utils::MockResponse;
    type Client = ();
    fn make(_: &(), _: impl Into<String>) -> Self { panic!("test model is injected") }
    async fn completion(&self, request: rig_core::completion::CompletionRequest) -> Result<rig_core::completion::CompletionResponse<Self::Response>, rig_core::completion::CompletionError> {
        self.inner.completion(request).await
    }
    async fn stream(&self, request: rig_core::completion::CompletionRequest) -> Result<rig_core::streaming::StreamingCompletionResponse<Self::StreamingResponse>, rig_core::completion::CompletionError> {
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
    let replacement = Arc::new(MemoryDatabase::create_context(f.dir.path().join("new-era")).unwrap());
    let sandbox = crate::tools::sandbox::Sandbox::new(f.dir.path().to_owned(), Default::default()).unwrap();
    let switched = WorkRuntime::new(f.runtime.clone(), replacement, "local-user", sandbox).unwrap();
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
}

#[tokio::test]
async fn driver_lifecycle_waiting_recovery_and_terminal_receipts() {
    let f = Fixture::new();
    let rt = runtime(&f);
    let mut req = create_request(&f);
    req.spec.budget.max_model_calls = Some(2);
    let id = rt.create(features(), req).unwrap().work_id;
    f.internal(id, InternalAction::Assign { session_id: format!("work-{id}-1"), environment_id: None, prior: None }).unwrap();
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
    let model = MockCompletionModel::from_stream_turns([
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
    let (sessions, _adapter) = super::execution_tests::sessions(&f, &rt, context, tools.clone(), model.clone()).await;
    let driver = WorkDriver::start(rt.clone(), runs, Arc::new(sessions), tools).await.unwrap();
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
    let calls = f.runtime.list_recent_tool_calls(20).await.unwrap();
    assert_eq!(calls.iter().filter(|c| c.outcome == Some(ToolOutcome::Succeeded)).count(), 2);
    assert_eq!(calls.iter().filter(|c| c.outcome == Some(ToolOutcome::RejectedBeforeDispatch)).count(), 2);
    assert_eq!(calls.iter().filter(|c| c.outcome == Some(ToolOutcome::FailedNoEffect)).count(), 2);
    assert!(calls.iter().all(|c| c.completed_at_ts.is_some()));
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
    let mut start = f2.work.claim_execution(&runs2, &reg, input.clone(), grants).unwrap().unwrap();
    let ctx2 = ContextCoordinator::new(f2.db.clone(), f2.runtime.clone()).unwrap();
    ctx2.begin_execution(&input, &start.scope.handle(), crate::runtime::conversation::ConversationTurnRecord::for_execution(&input).unwrap(), None).await.unwrap();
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
    let m2 = MockCompletionModel::default();
    let (sess2, _ad2) = super::execution_tests::sessions(&f2, &rt2, ctx2, reg.clone(), m2.clone()).await;
    let d2 = WorkDriver::start(rt2, runs2, Arc::new(sess2), reg).await.unwrap();
    let v2 = f2.view(wid);
    assert!(v2.attention.is_none() && v2.current_delivery.is_none() && v2.recovery.contains(&RecoveryReason::Interrupted) && m2.request_count() == 0);
    d2.stop(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn shutdown_timeout_reconcile_and_writer_draining() {
    let f = Fixture::new();
    let rt = runtime(&f);
    let ctx = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let reg = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let model = GateModel { inner: MockCompletionModel::default(), entered: Arc::new(tokio::sync::Notify::new()), release: Arc::new(tokio::sync::Semaphore::new(0)), active: Arc::new(AtomicUsize::new(0)), calls: Arc::new(AtomicUsize::new(0)) };
    let (sess, adapter) = super::execution_tests::sessions(&f, &rt, ctx.clone(), reg.clone(), model.clone()).await;
    let driver = WorkDriver::start(rt.clone(), runs.clone(), Arc::new(sess), reg.clone()).await.unwrap();
    let mut req = create_request(&f);
    req.spec.budget.max_tokens = Some(1_000_000);
    let id = rt.create(features(), req).unwrap().work_id;
    tokio::time::timeout(Duration::from_secs(15), model.entered.notified()).await.unwrap();
    assert!(model.active.load(Ordering::SeqCst) == 1 && driver.stop(Duration::from_millis(30)).await.is_err());
    assert_eq!((model.active.load(Ordering::SeqCst), f.view(id).usage.unsettled_calls, f.view(id).usage.open_segments), (0, 1, 1));
    drop((driver, adapter));
    use crate::harness::ledger::{AttemptLedger, AttemptPhase, ControlAction, ControlCommand, ControlStatus};
    let ledger = AttemptLedger::new(f.runtime.shared_state());
    let run = f.view(id).core.active_run.unwrap();
    let original = ledger.current(&run).unwrap().unwrap();
    ledger.recover().unwrap();
    ctx.recover_pending().await.unwrap();
    runs.recover_incomplete().await.unwrap();
    let quiet = MockCompletionModel::default();
    let (sess2, _ad2) = super::execution_tests::sessions(&f, &rt, ctx, reg.clone(), quiet.clone()).await;
    let restarted = WorkDriver::start(rt.clone(), runs, Arc::new(sess2), reg).await.unwrap();
    command(&rt, &f, id, WorkUserAction::Resume);
    let unresolved = ledger.current(&run).unwrap().unwrap();
    assert_eq!((unresolved.key.clone(), unresolved.phase, quiet.request_count()), (original.key, AttemptPhase::NeedsReconciliation, 0));
    let receipt = ledger.control(&unresolved.key, &ControlCommand {
        command_id: "observe-local-stop".into(), control_revision: unresolved.control_revision,
        action: ControlAction::Reconcile { outcome: AttemptPhase::Cancelled, actor: "fixture-operator".into(), evidence: "joined".into() },
    }).unwrap();
    assert_eq!(receipt.status, ControlStatus::Accepted);
    restarted.reconcile_attempt(&ledger.current(&run).unwrap().unwrap()).await.unwrap();
    let view = wait_for(&f, id, WorkPhase::NeedsRecovery).await;
    assert!(view.recovery.contains(&RecoveryReason::UsageUncertain) && quiet.request_count() == 0 && view.usage.unsettled_calls == 1);
    restarted.stop(Duration::from_secs(1)).await.unwrap();

    let f_fail = Fixture::new();
    let rt_fail = runtime(&f_fail);
    let ctx_fail = ContextCoordinator::new(f_fail.db.clone(), f_fail.runtime.clone()).unwrap();
    let reg_fail = Arc::new(ToolRegistry::new());
    let m_fail = GateModel { inner: MockCompletionModel::default(), entered: Arc::new(tokio::sync::Notify::new()), release: Arc::new(tokio::sync::Semaphore::new(0)), active: Arc::new(AtomicUsize::new(0)), calls: Arc::new(AtomicUsize::new(0)) };
    let (s_fail, _a_fail) = super::execution_tests::sessions(&f_fail, &rt_fail, ctx_fail, reg_fail.clone(), m_fail.clone()).await;
    let d_fail = WorkDriver::start(rt_fail.clone(), Arc::new(RunEngine::new(f_fail.runtime.clone())), Arc::new(s_fail), reg_fail).await.unwrap();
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
    use mmdb::native_memory::Actor;
    let f = Fixture::new();
    let rt = runtime(&f);
    let wid = rt.create(features(), create_request(&f)).unwrap().work_id;
    let ctx = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let reg = Arc::new(ToolRegistry::new());
    let (sess, _) = super::execution_tests::sessions(&f, &rt, ctx.clone(), reg.clone(), MockCompletionModel::default()).await;
    let driver = WorkDriver::start(rt.clone(), Arc::new(RunEngine::new(f.runtime.clone())), Arc::new(sess), reg).await.unwrap();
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
            store.append_history(OperationId::new(), HistoryInput { session: "cancelled-writer".into(), event_id: "e".into(), scope: mmdb::native_memory::Scope::Personal, kind: HistoryKind::Notice, media_type: "text/plain".into(), occurred_at_ms: 1, sources: vec![], expected_sequence: None }, b"ok".as_slice())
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
    let rt = runtime(&f);
    let (a, b) = (rt.create(features(), create_request(&f)).unwrap().work_id, rt.create(features(), create_request(&f)).unwrap().work_id);
    let ctx = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let reg = Arc::new(ToolRegistry::new());
    let model = GateModel {
        inner: MockCompletionModel::from_stream_turns([continue_turn(vec![1]), decision_turn(vec![1]), decision_turn(vec![]), continue_turn(vec![2]), decision_turn(vec![]), decision_turn(vec![2])]),
        entered: Arc::new(tokio::sync::Notify::new()), release: Arc::new(tokio::sync::Semaphore::new(0)), active: Default::default(), calls: Default::default(),
    };
    let (sess, _ad) = super::execution_tests::sessions(&f, &rt, ctx, reg.clone(), model.clone()).await;
    let driver = WorkDriver::start(rt.clone(), Arc::new(RunEngine::new(f.runtime.clone())), Arc::new(sess), reg).await.unwrap();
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
        assert!(serde_json::to_string(&request.chat_history).unwrap().contains(&expected.to_string()));
    }
    driver.stop(Duration::from_secs(2)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b3_two_slots_overlap_and_a_waiter_releases_its_slot() {
    let f = Fixture::new();
    let rt = runtime(&f);
    let [a, b, c] = ["first", "second", "third"].map(|name| {
        let root = f.dir.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let mut req = create_request(&f);
        req.spec.directories = vec![root];
        rt.create(features(), req).unwrap().work_id
    });
    let reg = Arc::new(ToolRegistry::new());
    let ctx = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let model = GateModel {
        inner: MockCompletionModel::from_stream_turns([decision_turn(vec![1]), decision_turn(vec![1]), decision_turn(vec![1])]),
        active: Default::default(), calls: Default::default(), entered: Default::default(), release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (sess, _ad) = super::execution_tests::sessions(&f, &rt, ctx, reg.clone(), model.clone()).await;
    let driver = WorkDriver::start_with_limits(2, false, rt, Arc::new(RunEngine::new(f.runtime.clone())), Arc::new(sess), reg).await.unwrap();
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
        let before = env.version().unwrap();
        assert!(before.files.contains_key("image.bin") && before.files.contains_key("local.conf") && !before.added_files.contains_key("local.conf"));
        assert!(!serde_json::to_string(&before).unwrap().contains("secret-one"));
        fs::write(env.directory.join("local.conf"), "secret-two").unwrap();
        assert_ne!(env.version().unwrap().digest, before.digest);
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
        let (afd, bfd) = (ae.root_handle().unwrap(), be.root_handle().unwrap());
        let p = Path::new("value.txt");
        environment::write(&afd, p, b"left").unwrap();
        environment::write(&bfd, p, b"right").unwrap();
        assert_eq!((fs::read(r.join(p)).unwrap(), environment::read(&afd, p).unwrap(), environment::read(&bfd, p).unwrap()), (b"source\n".to_vec(), b"left".to_vec(), b"right".to_vec()));
        let ver = ae.version().unwrap().digest;
        fs::write(ae.directory.join("new.txt"), "additional").unwrap();
        assert_ne!(ver, ae.version().unwrap().digest);
        std::os::unix::fs::symlink(&r, ae.directory.join("foreign")).unwrap();
        for bad in ["foreign/value.txt", "../value.txt", ".git", "/etc/passwd"] {
            assert!(environment::write(&afd, Path::new(bad), b"attack").is_err());
        }
        assert!(rt.prepare_environment(a, &pa).is_err());
        git(&ae.directory, &["update-index", "--assume-unchanged", "value.txt"]);
        assert!(ae.version().is_err());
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
        assert_eq!((fs::read(env.directory.join("private")).unwrap(), rt2.store.require::<EnvironmentRecord>(&key).unwrap().value.id), (b"keep".to_vec(), env.id));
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
        f.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: Some(env.id.clone()), prior: None }).unwrap();
        let input = execution_tests::reserve(&f, id);
        let registry = ToolRegistry::new();
        let mut grants = crate::work::coding_tools::assemble(&rt, &input, &project).unwrap();
        grants.iter_mut().find(|g| g.tool.name == "project_write").unwrap().tool.name = "fixture_write".into();
        let start = execution_tests::claim(&f, &registry, input, grants);
        let _ctx = execution_tests::deliver(&f, &start).await;
        let root = start.scope.handle();
        let child = root.child("file-child", &["fixture_write".to_string()].into_iter().collect()).unwrap();
        async fn call(reg: &ToolRegistry, h: &ExecutionHandle, name: &str, id: &str, args: serde_json::Value) -> serde_json::Value {
            let inv = ToolInvocationContext::new(h.scope(), h.features()).with_execution(Some(h.clone())).with_run(h.run().clone()).with_invocation_id(id);
            let res = reg.execution_snapshot(h).execute(name, &args, &inv).await.unwrap();
            assert!(res.success, "{:?}", res.error);
            res.output
        }
        call(&registry, &child, "fixture_write", "set-config", json!({"path":"local.conf","content":"pass"})).await;
        assert_eq!(call(&registry, &root, "shell", "validate", json!({"verify":true,"validationInputs":["local.conf"],"command":"grep -qx pass local.conf"})).await["verified"], true);
        let frozen = call(&registry, &root, "code_evidence", "freeze", json!({})).await;
        let artifacts: Vec<ArtifactEvidence> = serde_json::from_value(frozen["report_artifacts"].clone()).unwrap();
        crate::work::coding_tools::check_delivery(&f.work.store, id, &artifacts).unwrap();
        fs::write(env.directory.join("local.conf"), "fail").unwrap();
        assert!(crate::work::coding_tools::check_delivery(&f.work.store, id, &artifacts).is_err());
    }
}
