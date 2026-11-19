use super::*;
use crate::runtime::{context::ContextCoordinator, run::RunEngine};
use crate::tools::{registry::ToolRegistry, types::ToolOutcome};
use crate::work::{
    context::{SaveContent, WorkContext},
    driver::WorkDriver,
    ContentKind, ResearchSpec, WorkCommandRequest, WorkCreateRequest, WorkRuntime, WorkUserAction,
};
use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
use serde_json::json;
use std::{path::PathBuf, sync::atomic::Ordering, time::Duration};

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
            budget: WorkBudget {
                max_model_calls: Some(12),
                max_tokens: None,
                max_active_ms: None,
            },
        },
    }
}
fn command(runtime: &WorkRuntime, f: &Fixture, id: WorkId, action: WorkUserAction) -> WorkReceipt {
    runtime
        .command(
            features(),
            id,
            WorkCommandRequest {
                operation_id: OperationId::new(),
                expected_revision: f.view(id).revision,
                text: "Explicit human action".into(),
                action,
            },
        )
        .unwrap()
}
fn source(identity: &str) -> SaveContent {
    SaveContent {
        identity: identity.into(),
        work_id: None,
        binding: None,
        run_id: None,
        kind: ContentKind::Input,
        body: "original source text 😀".into(),
        sources: vec![],
    }
}

#[test]
fn ready_work_keeps_commit_order_when_wall_clock_moves_backwards() {
    let f = Fixture::new();
    let mut expected = Vec::new();
    for at_ms in [2000, 1000] {
        let user = f.user("queue this work");
        let request = CreateWork {
            operation_id: OperationId::new(),
            spec: f.spec(&user, CompletionPolicy::HumanReview),
            related_work: None,
        };
        let change = crate::work::transition::create(&request, &user, at_ms).unwrap();
        let receipt = f
            .engine
            .commit_reserved(
                None,
                &change,
                request.operation_id,
                "queue order fixture",
                None,
            )
            .unwrap();
        expected.push(receipt.work_id);
    }
    let f = f.reopen();
    let ready = f.engine.store.ordinary_ready(None, 2).unwrap();
    assert_eq!(
        ready
            .items
            .into_iter()
            .map(|w| w.work_id)
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn content_ack_loss_reopens_exact_original_and_cleared_era_never_replays() {
    let f = Fixture::new();
    let content = WorkContext::new(f.engine.clone());
    content.fail_after_mmdb.store(true, Ordering::SeqCst);
    assert!(matches!(
        content.save(source("original")),
        Err(WorkError::CommitUnknown { .. })
    ));
    drop(content);
    let f = f.reopen();
    let content = WorkContext::new(f.engine.clone());
    content.recover().unwrap();
    let first = content.save(source("original")).unwrap();
    let repeated = content.save(source("original")).unwrap();
    assert_eq!(first.pin, repeated.pin);
    let mut conflict = source("original");
    conflict.body.push('!');
    assert!(matches!(
        content.save(conflict),
        Err(WorkError::IdempotencyConflict)
    ));
    content.fail_after_mmdb.store(true, Ordering::SeqCst);
    assert!(content.save(source("pending-before-reset")).is_err());
    drop(content);
    // A fresh context era with the existing state journal is the reset boundary.
    let replacement =
        Arc::new(MemoryDatabase::create_context(f.dir.path().join("new-era")).unwrap());
    let engine =
        Arc::new(WorkEngine::new(f.runtime.clone(), replacement.clone(), "local-user").unwrap());
    let content = WorkContext::new(engine);
    content.recover().unwrap();
    assert!(content.save(source("pending-before-reset")).is_err());
    assert_eq!(
        replacement
            .context(ContextAccess::new("local-user", Actor::System))
            .unwrap()
            .history_position("work-intake")
            .unwrap(),
        0
    );
}

#[test]
fn intake_retries_preserve_originals_and_cas_without_rebasing() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let request = create_request(&f);
    let first = runtime.create(features(), request.clone()).unwrap();
    assert_eq!(
        first.work_id,
        runtime.create(features(), request.clone()).unwrap().work_id
    );
    let mut changed = request;
    changed.spec.goal.push('!');
    assert!(matches!(
        runtime.create(features(), changed),
        Err(WorkError::IdempotencyConflict)
    ));
    let id = first.work_id;
    let initial = f.view(id);
    let read = runtime
        .read(id, &initial.spec.definition.goal, 0, 65536)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&read.bytes).unwrap()["text"],
        "Compare the supplied source and save an evidence-linked report"
    );
    let pause = WorkCommandRequest {
        operation_id: OperationId::new(),
        expected_revision: initial.revision,
        text: "Pause while I verify the source".into(),
        action: WorkUserAction::Pause,
    };
    let receipt = runtime.command(features(), id, pause.clone()).unwrap();
    let duplicate = runtime.command(features(), id, pause.clone()).unwrap();
    assert_eq!(receipt.revision, duplicate.revision);
    let stale = WorkCommandRequest {
        operation_id: OperationId::new(),
        ..pause
    };
    assert!(
        matches!(runtime.command(features(), id, stale.clone()), Err(WorkError::RevisionConflict { actual, .. }) if actual == receipt.revision)
    );
    command(&runtime, &f, id, WorkUserAction::Resume);
    assert!(
        matches!(runtime.command(features(), id, stale), Err(WorkError::RevisionConflict { actual, .. }) if actual == receipt.revision)
    );
    let other = runtime
        .create(features(), create_request(&f))
        .unwrap()
        .work_id;
    assert!(matches!(
        runtime.read(other, &initial.spec.definition.goal, 0, 1024),
        Err(WorkError::Unauthorized)
    ));
    let mut outside = create_request(&f);
    outside.spec.directories = vec![PathBuf::from("/")];
    assert!(runtime.create(features(), outside).is_err());
    let mut origin = create_request(&f);
    origin.spec.web_origins = vec!["https://example.com/path".into()];
    assert!(runtime.create(features(), origin).is_err());
}

async fn wait_for(f: &Fixture, id: WorkId, phase: WorkPhase) -> WorkView {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let view = f.view(id);
            if view.phase == phase && view.active_run.is_none() {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {phase:?}, got {:?}", f.view(id)))
}

#[tokio::test]
async fn driver_reports_waits_resumes_and_delivers_only_after_terminal_receipts() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let mut request = create_request(&f);
    request.spec.budget.max_model_calls = Some(2);
    let id = runtime.create(features(), request).unwrap().work_id;
    f.internal(
        id,
        InternalAction::Assign {
            session_id: format!("work-{id}-1"),
            environment_id: None,
        },
    )
    .unwrap();
    let view = f.view(id);
    let goal = view.spec.definition.goal.clone();
    let artifact = runtime
        .context
        .save(SaveContent {
            identity: "saved-research-artifact".into(),
            work_id: Some(id),
            binding: view.assignment,
            run_id: None,
            kind: ContentKind::Artifact {
                artifact_id: "comparison".into(),
                version: 1,
                title: "Research result".into(),
            },
            body: "A verified comparison of the supplied original.".into(),
            sources: vec![goal.clone()],
        })
        .unwrap();
    let catalog = runtime.artifacts(id, None, 1).unwrap();
    assert_eq!(catalog.items.len(), 1);
    assert_eq!(catalog.items[0].pin, artifact.pin);
    assert!(
        matches!(&catalog.items[0].kind, ContentKind::Artifact { artifact_id, version: 1, .. } if artifact_id == "comparison")
    );
    assert!(runtime
        .artifacts(id, Some("artifact/another-work/"), 1)
        .is_err());
    let foreign = f.history(
        HistoryKind::Notice,
        None,
        vec![],
        "Transcript is not an owned research source",
    );
    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call(
                "bad-source",
                "work_save_artifact",
                json!({"artifact_id":"invalid-source","version":1,"title":"bad source","body":"must not be saved","sources":[foreign]}),
            ),
            MockStreamEvent::tool_call(
                "bad-note-source",
                "context",
                json!({"request":{"command":"save_note","text":"must not be saved","sources":[foreign]}}),
            ),
            MockStreamEvent::tool_call(
                "ask",
                "work_request_input",
                json!({"body":"A decision is needed", "question":"Which detail should be emphasized?", "choices":["Shutdown","Joining"], "processed_inputs":[1],"artifacts":[],"new_sources":[]}),
            ),
            MockStreamEvent::tool_call("after-report", "unavailable_tool", json!({})),
            MockStreamEvent::final_response_with_total_tokens(70),
        ],
        vec![
            MockStreamEvent::tool_call(
                "deliver",
                "work_report",
                json!({"body":"The result is saved for review", "processed_inputs":[2], "artifacts":[{"requirement":"requirement-1","artifact":artifact.pin,"evidence":[goal]}],"new_sources":[],"next":"deliver","next_action":null}),
            ),
            MockStreamEvent::tool_call(
                "late-write",
                "work_save_artifact",
                json!({"artifact_id":"forbidden-after-report","version":1,"title":"late","body":"must not execute","sources":[]}),
            ),
            MockStreamEvent::final_response_with_total_tokens(90),
        ],
    ]);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let tools = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let (sessions, _adapter) =
        super::execution_tests::sessions(&f, &runtime, context, tools.clone(), model.clone()).await;
    let driver = WorkDriver::start(runtime.clone(), runs.clone(), Arc::new(sessions), tools)
        .await
        .unwrap();
    // B3 recognizes the assigned-but-never-dispatched first round.
    let waiting = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
    assert_eq!(
        model.request_count(),
        1,
        "report must end without a summary model call"
    );
    let question = match runtime
        .query(WorkQuery::Attention {
            work_id: id,
            after: 0,
            limit: 50,
        })
        .unwrap()
    {
        WorkQueryResult::Attention(p) => p.items[0].clone(),
        _ => panic!(),
    };
    assert_eq!(question.id, waiting.attention.unwrap());
    assert!(!waiting.recovery.contains(&RecoveryReason::UnknownEffects));
    assert!(runtime.artifact(id, "invalid-source", 1).is_err());
    command(&runtime, &f, id, WorkUserAction::Pause);
    command(
        &runtime,
        &f,
        id,
        WorkUserAction::Answer {
            attention: question.id,
            expected_attention_revision: question.revision,
        },
    );
    assert_eq!(f.view(id).phase, WorkPhase::Paused);
    assert_eq!(model.request_count(), 1);
    command(&runtime, &f, id, WorkUserAction::Resume);
    let review = wait_for(&f, id, WorkPhase::Reviewable).await;
    assert_eq!(model.request_count(), 2);
    assert_eq!(review.usage.total_tokens, 160);
    assert!(runtime.artifact(id, "forbidden-after-report", 1).is_err());
    let calls = f.runtime.list_recent_tool_calls(20).await.unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.outcome == Some(ToolOutcome::Succeeded))
            .count(),
        2
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.outcome == Some(ToolOutcome::RejectedBeforeDispatch))
            .count(),
        2
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.outcome == Some(ToolOutcome::FailedNoEffect))
            .count(),
        2
    );
    assert!(calls.iter().all(|c| c.completed_at_ts.is_some()));
    command(
        &runtime,
        &f,
        id,
        WorkUserAction::Accept {
            cycle_no: review.cycle_no,
            spec_revision: review.spec.revision,
            delivery_version: review.current_delivery.unwrap(),
        },
    );
    assert_eq!(f.view(id).phase, WorkPhase::Completed);
    driver.stop(Duration::from_secs(2)).await.unwrap();
    assert_eq!(
        runtime.artifact(id, "comparison", 1).unwrap().pin,
        artifact.pin
    );
    let stored = runtime.read(id, &artifact.pin, 0, 65536).unwrap();
    assert_eq!(stored.bytes.len(), artifact.bytes);
}

#[tokio::test]
async fn recovery_requires_a_matching_report_tool_receipt_even_with_completed_run() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let id = runtime
        .create(features(), create_request(&f))
        .unwrap()
        .work_id;
    let input = super::execution_tests::reserve(&f, id);
    let registry = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let grants =
        crate::work::tools::assemble(&runtime, &input, &f.view(id).spec.definition).unwrap();
    let report = grants
        .iter()
        .find(|t| t.tool.name == "work_request_input")
        .unwrap()
        .tool
        .handler
        .clone();
    let mut start = f
        .engine
        .claim_execution(&runs, &registry, input.clone(), grants)
        .unwrap()
        .unwrap();
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    context
        .begin_execution(
            &input,
            &start.scope.handle(),
            crate::runtime::conversation::ConversationTurnRecord::for_execution(&input).unwrap(),
            None,
        )
        .await
        .unwrap();
    let handle = start.scope.handle();
    let invocation =
        crate::tools::types::ToolInvocationContext::new(handle.scope(), handle.features())
            .with_run(input.run.clone())
            .with_execution(Some(handle.clone()))
            .with_invocation_id("stable-report");
    let payload = json!({"body":"saved proposal", "question":"Proceed?","choices":["Yes","No"],"processed_inputs":[1],"artifacts":[],"new_sources":[]});
    let receipt = report.execute(&payload, &invocation).await.unwrap();
    assert_eq!(
        report.execute(&payload, &invocation).await.unwrap(),
        receipt,
        "same report invocation must find its original receipt"
    );
    let mut changed = payload;
    changed["body"] = "changed".into();
    assert!(report.execute(&changed, &invocation).await.is_err());
    // The handler committed, then the tool-result boundary was lost. A completed
    // run alone cannot turn that proposal into an applied decision or delivery.
    start.run.complete().await.unwrap();
    handle.finish_active(1).await.unwrap();
    drop(handle);
    drop(start);
    let model = MockCompletionModel::default();
    let (sessions, _adapter) =
        super::execution_tests::sessions(&f, &runtime, context, registry.clone(), model.clone())
            .await;
    let driver = WorkDriver::start(runtime.clone(), runs, Arc::new(sessions), registry)
        .await
        .unwrap();
    let view = f.view(id);
    assert!(view.attention.is_none());
    assert!(view.current_delivery.is_none());
    assert!(view.recovery.contains(&RecoveryReason::Interrupted));
    assert_eq!(model.request_count(), 0);
    driver.stop(Duration::from_secs(1)).await.unwrap();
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
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
impl rig_core::completion::CompletionModel for GateModel {
    type Response = rig_core::test_utils::MockResponse;
    type StreamingResponse = rig_core::test_utils::MockResponse;
    type Client = ();
    fn make(_: &(), _: impl Into<String>) -> Self {
        panic!("test model is injected")
    }
    async fn completion(
        &self,
        request: rig_core::completion::CompletionRequest,
    ) -> Result<
        rig_core::completion::CompletionResponse<Self::Response>,
        rig_core::completion::CompletionError,
    > {
        self.inner.completion(request).await
    }
    async fn stream(
        &self,
        request: rig_core::completion::CompletionRequest,
    ) -> Result<
        rig_core::streaming::StreamingCompletionResponse<Self::StreamingResponse>,
        rig_core::completion::CompletionError,
    > {
        self.active.fetch_add(1, Ordering::SeqCst);
        let _lease = ActiveCall(self.active.clone());
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        let permit = self.release.acquire().await.unwrap();
        permit.forget();
        self.inner.stream(request).await
    }
}

#[tokio::test]
async fn shutdown_timeout_joins_execution_and_restart_preserves_unknown_usage() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let model = GateModel {
        inner: MockCompletionModel::default(),
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
        active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let (sessions, adapter) = super::execution_tests::sessions(
        &f,
        &runtime,
        context.clone(),
        registry.clone(),
        model.clone(),
    )
    .await;
    let driver = WorkDriver::start(
        runtime.clone(),
        runs.clone(),
        Arc::new(sessions),
        registry.clone(),
    )
    .await
    .unwrap();
    let mut request = create_request(&f);
    request.spec.budget.max_tokens = Some(1_000_000);
    let id = runtime.create(features(), request).unwrap().work_id;
    tokio::time::timeout(Duration::from_secs(15), model.entered.notified())
        .await
        .unwrap();
    assert_eq!(model.active.load(Ordering::SeqCst), 1);
    assert!(driver.stop(Duration::from_millis(30)).await.is_err());
    assert_eq!(
        model.active.load(Ordering::SeqCst),
        0,
        "stop must join every local execution future"
    );
    assert_eq!(f.view(id).usage.unsettled_calls, 1);
    assert_eq!(f.view(id).usage.open_segments, 1);
    drop(driver);
    drop(adapter);
    use crate::harness::ledger::{
        AttemptLedger, AttemptPhase, ControlAction, ControlCommand, ControlStatus,
    };
    let ledger = AttemptLedger::new(f.runtime.shared_state());
    let run = f.view(id).active_run.unwrap();
    let original = ledger.current(&run).unwrap().unwrap();
    ledger.recover().unwrap();
    context.recover_pending().await.unwrap();
    runs.recover_incomplete().await.unwrap();
    let quiet = MockCompletionModel::default();
    let (sessions, _adapter) =
        super::execution_tests::sessions(&f, &runtime, context, registry.clone(), quiet.clone())
            .await;
    let restarted = WorkDriver::start(runtime.clone(), runs, Arc::new(sessions), registry)
        .await
        .unwrap();
    assert_eq!(quiet.request_count(), 0);
    command(&runtime, &f, id, WorkUserAction::Resume);
    let unresolved = ledger.current(&run).unwrap().unwrap();
    assert_eq!(unresolved.key, original.key);
    assert_eq!(unresolved.phase, AttemptPhase::NeedsReconciliation);
    assert_eq!(f.view(id).active_run.as_deref(), Some(run.as_str()));
    assert_eq!(quiet.request_count(), 0);
    let receipt = ledger
        .control(
            &unresolved.key,
            &ControlCommand {
                command_id: "observe-local-stop".into(),
                control_revision: unresolved.control_revision,
                action: ControlAction::Reconcile {
                    outcome: AttemptPhase::Cancelled,
                    actor: "fixture-operator".into(),
                    evidence: "original local execution joined; provider usage unavailable".into(),
                },
            },
        )
        .unwrap();
    assert_eq!(receipt.status, ControlStatus::Accepted);
    restarted
        .reconcile_attempt(&ledger.current(&run).unwrap().unwrap())
        .await
        .unwrap();
    let view = wait_for(&f, id, WorkPhase::NeedsRecovery).await;
    assert!(view.recovery.contains(&RecoveryReason::UsageUncertain));
    assert_eq!(quiet.request_count(), 0);
    assert_eq!(view.usage.unsettled_calls, 1);
    restarted.stop(Duration::from_secs(1)).await.unwrap();
}

fn decision_turn(processed: Vec<u64>) -> Vec<MockStreamEvent> {
    vec![
        MockStreamEvent::tool_call(
            "question",
            "work_request_input",
            json!({"body":"Waiting for a decision", "question":"Proceed to the next detail?", "choices":["Yes","No"],"processed_inputs":processed,"artifacts":[],"new_sources":[]}),
        ),
        MockStreamEvent::final_response_with_total_tokens(10),
    ]
}
fn continue_turn(processed: Vec<u64>) -> Vec<MockStreamEvent> {
    vec![
        MockStreamEvent::tool_call(
            "continue",
            "work_report",
            json!({"body":"Processed new instructions", "processed_inputs":processed,"artifacts":[],"new_sources":[],"next":"continue","next_action":"Investigate the next detail"}),
        ),
        MockStreamEvent::final_response_with_total_tokens(10),
    ]
}
fn answer_current(runtime: &WorkRuntime, f: &Fixture, id: WorkId) {
    let current = f.view(id).attention.unwrap();
    let question = match runtime
        .query(WorkQuery::Attention {
            work_id: id,
            after: current - 1,
            limit: 1,
        })
        .unwrap()
    {
        WorkQueryResult::Attention(page) => page.items[0].clone(),
        _ => panic!(),
    };
    command(
        runtime,
        f,
        id,
        WorkUserAction::Answer {
            attention: question.id,
            expected_attention_revision: question.revision,
        },
    );
}
#[tokio::test]
async fn two_works_rotate_and_answer_priority_cannot_starve_the_other_work() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let a = runtime
        .create(features(), create_request(&f))
        .unwrap()
        .work_id;
    let b = runtime
        .create(features(), create_request(&f))
        .unwrap()
        .work_id;
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let model = GateModel {
        inner: MockCompletionModel::from_stream_turns([
            continue_turn(vec![1]),
            decision_turn(vec![1]),
            decision_turn(vec![]),
            continue_turn(vec![2]),
            decision_turn(vec![]),
            decision_turn(vec![2]),
        ]),
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
        active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let (sessions, _adapter) =
        super::execution_tests::sessions(&f, &runtime, context, registry.clone(), model.clone())
            .await;
    let driver = WorkDriver::start(runtime.clone(), runs, Arc::new(sessions), registry)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(15), model.entered.notified())
        .await
        .unwrap();

    model.release.add_permits(3);
    wait_for(&f, a, WorkPhase::NeedsAnswer).await;
    wait_for(&f, b, WorkPhase::NeedsAnswer).await;
    assert_eq!(model.calls.load(Ordering::SeqCst), 3);
    // Drain prior notification, then hold A's priority round while B's answer
    // arrives. A's ordinary continuation gets its turn before the next priority answer.
    while tokio::time::timeout(Duration::from_millis(1), model.entered.notified())
        .await
        .is_ok()
    {}
    answer_current(&runtime, &f, a);
    tokio::time::timeout(Duration::from_secs(15), model.entered.notified())
        .await
        .unwrap();
    answer_current(&runtime, &f, b);
    model.release.add_permits(3);
    wait_for(&f, a, WorkPhase::NeedsAnswer).await;
    wait_for(&f, b, WorkPhase::NeedsAnswer).await;
    assert_eq!(model.calls.load(Ordering::SeqCst), 6);
    for (request, expected) in model.inner.requests().iter().zip([a, b, a, a, a, b]) {
        assert!(
            serde_json::to_string(&request.chat_history)
                .unwrap()
                .contains(&expected.to_string()),
            "wrong work acquired the shared slot"
        );
    }
    driver.stop(Duration::from_secs(2)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_a_disconnected_call_that_still_owns_storage() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let id = runtime
        .create(features(), create_request(&f))
        .unwrap()
        .work_id;
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let (sessions, _adapter) = super::execution_tests::sessions(
        &f,
        &runtime,
        context,
        registry.clone(),
        MockCompletionModel::default(),
    )
    .await;
    let driver = WorkDriver::start(runtime.clone(), runs, Arc::new(sessions), registry)
        .await
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let owner = runtime.clone();
    let caller = tokio::spawn(async move {
        let content = owner.context.clone();
        owner
            .blocking(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                content
                    .save(SaveContent {
                        identity: "disconnected-source-save".into(),
                        work_id: Some(id),
                        binding: None,
                        run_id: None,
                        kind: ContentKind::Source {
                            location: "fixture".into(),
                            truncated: false,
                        },
                        body: "saved after disconnect".into(),
                        sources: vec![],
                    })
                    .map_err(Into::into)
            })
            .await
    });
    entered_rx.await.unwrap();
    caller.abort();
    let _ = caller.await;
    let stopping = driver.clone();
    let mut stop = tokio::spawn(async move { stopping.stop(Duration::from_secs(2)).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut stop)
            .await
            .is_err(),
        "shutdown returned while a detached call still owned storage"
    );
    release_tx.send(()).unwrap();
    stop.await.unwrap().unwrap();
    let page = runtime.context.list(id, None, 50).unwrap();
    assert!(page
        .items
        .iter()
        .any(|r| matches!(&r.kind,ContentKind::Source { location,.. } if location=="fixture")));
}

#[tokio::test]
async fn failed_stop_receipt_still_reclaims_the_execution_task() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let model = GateModel {
        inner: MockCompletionModel::default(),
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
        active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let (sessions, _adapter) =
        super::execution_tests::sessions(&f, &runtime, context, registry.clone(), model.clone())
            .await;
    let driver = WorkDriver::start(runtime.clone(), runs, Arc::new(sessions), registry)
        .await
        .unwrap();
    runtime.create(features(), create_request(&f)).unwrap();
    tokio::time::timeout(Duration::from_secs(15), model.entered.notified())
        .await
        .unwrap();
    f.engine.store.fail_commit_ack.store(true, Ordering::SeqCst);
    let result = tokio::time::timeout(Duration::from_secs(3), driver.stop(Duration::from_secs(2)))
        .await
        .unwrap();
    assert!(result.is_err());
    assert_eq!(model.active.load(Ordering::SeqCst), 0);
    assert!(
        runtime.create(features(), create_request(&f)).is_err(),
        "failed driver must close admission"
    );
}

#[test]
fn interrupted_dispatch_index_upgrade_is_idempotent_and_recovers_pending_inputs() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let _input = super::execution_tests::reserve(&f, id);
    let state = f.runtime.shared_state();
    let namespace = crate::work::store::NAMESPACE;
    let pending = state
        .scan_prefix(namespace, format!("pending_input/{id}/"), 50)
        .unwrap();
    let mut deletes = pending
        .into_iter()
        .map(|e| mmdb::StateMutation::Delete {
            key: e.key,
            expected_revision: None,
        })
        .collect::<Vec<_>>();
    deletes.push(mmdb::StateMutation::Delete {
        key: b"meta/dispatch_indices_v2".to_vec(),
        expected_revision: None,
    });
    state.apply(namespace, deletes).unwrap();
    drop(state);
    let f = f.reopen();
    let pending = f
        .runtime
        .shared_state()
        .scan_prefix(namespace, format!("pending_input/{id}/"), 50)
        .unwrap();
    assert_eq!(pending.len(), 1);
    // Simulate another interruption before the upgrade marker is durable, with
    // the backfilled active index already present.
    f.runtime
        .shared_state()
        .apply(
            namespace,
            vec![mmdb::StateMutation::Delete {
                key: b"meta/dispatch_indices_v2".to_vec(),
                expected_revision: None,
            }],
        )
        .unwrap();
    let f = f.reopen();
    f.command(id, UserAction::Pause).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::Paused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_drains_context_storage_after_the_turn_caller_is_aborted() {
    use mmdb::context::{ContextAccess, HistoryInput, HistoryKind};
    use mmdb::native_memory::{Actor, Scope};
    let f = Fixture::new();
    let runtime = runtime(&f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let (sessions, _) = super::execution_tests::sessions(
        &f,
        &runtime,
        context.clone(),
        registry.clone(),
        MockCompletionModel::default(),
    )
    .await;
    let driver = WorkDriver::start(runtime, runs, Arc::new(sessions), registry)
        .await
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let writer = context.clone();
    let caller = tokio::spawn(async move {
        writer
            .call(
                ContextAccess::new("local-user", Actor::System),
                move |store| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    store.append_history(
                        OperationId::new(),
                        HistoryInput {
                            session: "cancelled-context-writer".into(),
                            event_id: "terminal-evidence".into(),
                            scope: Scope::Personal,
                            kind: HistoryKind::Notice,
                            media_type: "text/plain".into(),
                            occurred_at_ms: 1,
                            sources: vec![],
                            expected_sequence: None,
                        },
                        "persisted after caller cancellation".as_bytes(),
                    )
                },
            )
            .await
    });
    entered_rx.await.unwrap();
    caller.abort();
    let _ = caller.await;
    let stopping = driver.clone();
    let mut stop = tokio::spawn(async move { stopping.stop(Duration::from_secs(2)).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut stop)
            .await
            .is_err(),
        "driver returned before the cancelled context writer released storage"
    );
    release_tx.send(()).unwrap();
    stop.await.unwrap().unwrap();
    assert_eq!(
        f.db.context(ContextAccess::new("local-user", Actor::System))
            .unwrap()
            .history_position("cancelled-context-writer")
            .unwrap(),
        1
    );
}

/// A provider waiting for its peer proves actual overlap, and pending human
/// decisions must free both slots for a third independent work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b3_two_slots_overlap_and_a_waiter_releases_its_slot() {
    let f = Fixture::new();
    let runtime = runtime(&f);
    let [a, b, c] = ["first", "second", "third"].map(|name| {
        let root = f.dir.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let mut request = create_request(&f);
        request.spec.directories = vec![root];
        runtime.create(features(), request).unwrap().work_id
    });
    let registry = Arc::new(ToolRegistry::new());
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let runs = Arc::new(RunEngine::new(f.runtime.clone()));
    let model = GateModel {
        inner: MockCompletionModel::from_stream_turns([
            decision_turn(vec![1]),
            decision_turn(vec![1]),
            decision_turn(vec![1]),
        ]),
        active: Default::default(),
        calls: Default::default(),
        entered: Default::default(),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (sessions, _adapter) =
        super::execution_tests::sessions(&f, &runtime, context, registry.clone(), model.clone())
            .await;
    let driver = WorkDriver::start_with_limits(
        2,
        false,
        runtime.clone(),
        runs,
        Arc::new(sessions),
        registry,
    )
    .await
    .unwrap();
    let wait_calls = |n| {
        let model = model.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while model.calls.load(Ordering::SeqCst) != n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    };
    wait_calls(2).await;
    assert_eq!(model.active.load(Ordering::SeqCst), 2);
    assert_eq!(f.view(a).phase, WorkPhase::Running);
    assert_eq!(f.view(b).phase, WorkPhase::Running);
    assert_eq!(f.view(c).phase, WorkPhase::Queued);
    model.release.add_permits(1);
    wait_calls(3).await;
    assert_eq!(model.active.load(Ordering::SeqCst), 2);
    assert!([a, b]
        .iter()
        .any(|id| f.view(*id).phase == WorkPhase::NeedsAnswer));
    model.release.add_permits(2);
    for id in [a, b, c] {
        let v = wait_for(&f, id, WorkPhase::NeedsAnswer).await;
        assert_eq!(v.usage.model_calls, 1);
    }
    driver.stop(Duration::from_secs(5)).await.unwrap();
}
