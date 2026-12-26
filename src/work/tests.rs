use super::{model::*, WorkRuntime};
use crate::runtime::store::RuntimeStore;
use miumiu_core::{FeatureSnapshot, WorkBinding, WorkId};
use mmdb::context::{ContextAccess, HistoryInput, HistoryKind, RecordPin};
use mmdb::{Actor, Database, OperationId, Scope};
use serde_json::json;
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, Arc, Barrier},
};

struct Fixture {
    dir: tempfile::TempDir,
    work: Arc<WorkRuntime>,
    runtime: Arc<RuntimeStore>,
    db: Arc<Database>,
}
struct Round {
    binding: WorkBinding,
    id: String,
    inputs: Vec<u64>,
}

pub(super) fn open_runtime(
    dir: &std::path::Path,
    runtime: Arc<RuntimeStore>,
    db: Arc<Database>,
    owner: &str,
) -> WorkResult<Arc<WorkRuntime>> {
    let sandbox = crate::tools::sandbox::Sandbox::new(dir.to_owned(), Default::default()).unwrap();
    WorkRuntime::with_options(
        runtime,
        db,
        owner,
        WorkBudget::default(),
        sandbox.clone(),
        sandbox.root().join(".test-work-environments"),
        None,
    )
}
pub(super) fn create_work(
    work: &WorkRuntime,
    user: &UserAuthority,
    op: OperationId,
    spec: SpecDraft,
    related: Option<WorkId>,
) -> WorkResult<WorkReceipt> {
    let d = super::runtime::digest(&("create", &user.source, related, &spec))?;
    work.create_work_with_digest(user, op, spec, related, &d)
}
pub(super) fn command_work(
    work: &WorkRuntime,
    user: &UserAuthority,
    id: WorkId,
    expected_revision: u64,
    op: OperationId,
    action: &WorkUserAction,
    spec: Option<&SpecDraft>,
) -> WorkResult<WorkReceipt> {
    let d = super::runtime::digest(&("user_command", &user.source, id, expected_revision, action, spec))?;
    let gate = work.gate(id);
    let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
    let res = work.command_work_locked(user, id, expected_revision, op, action, spec, &d);
    work.refresh_control(&mut control, op, &res);
    res
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(RuntimeStore::open(dir.path().join("state")).unwrap());
        let db = Arc::new(Database::create(dir.path().join("context")).unwrap());
        let work = open_runtime(dir.path(), runtime.clone(), db.clone(), "local-user").unwrap();
        Self { dir, work, runtime, db }
    }
    fn work_runtime(&self) -> Arc<WorkRuntime> {
        self.work.open_admission();
        self.work.clone()
    }
    fn reopen(self) -> Self {
        let Self { dir, work, runtime, db } = self;
        drop((work, runtime, db));
        let runtime = Arc::new(RuntimeStore::open(dir.path().join("state")).unwrap());
        let db = Arc::new(Database::open(dir.path().join("context")).unwrap());
        let work = open_runtime(dir.path(), runtime.clone(), db.clone(), "local-user").unwrap();
        Self { dir, work, runtime, db }
    }
    fn history(&self, kind: HistoryKind, round: Option<&Round>, sources: Vec<RecordPin>, text: &str) -> RecordPin {
        let mut access = ContextAccess::new("local-user", Actor::System);
        let session = round.map_or_else(|| "front".into(), |r| format!("worker-{}", r.binding.work_id));
        access.session = Some(session.clone());
        access.run = round.map(|r| r.id.clone());
        let store = self.db.context(access).unwrap();
        // A round's records belong to its turn, which the first one opens.
        use mmdb::context::{TurnKind, TurnMark, TurnState};
        let turn = match round.map(|r| store.turn(&session, &r.id).unwrap()) {
            None | Some(Some(TurnState::Closed(_))) => TurnMark::once(TurnKind::Notice),
            Some(Some(TurnState::Open(_))) => TurnMark::Continue,
            Some(None) => TurnMark::Open { kind: TurnKind::Work },
        };
        let input = HistoryInput {
            sources, session, topic_id: None, event_id: uuid::Uuid::new_v4().to_string(), scope: Scope::Personal,
            kind, turn, media_type: "text/plain".into(), occurred_at_ms: 1, expected_sequence: None,
        };
        store.append_history(OperationId::new(), input, text.as_bytes()).unwrap().pin
    }
    fn user(&self, text: &str) -> UserAuthority {
        UserAuthority::from_local_input(self.history(HistoryKind::UserMessage, None, vec![], text), FeatureSnapshot::default())
    }
    fn spec(&self, user: &UserAuthority, completion: CompletionPolicy) -> SpecDraft {
        SpecDraft {
            personal_goal: None, harness: Default::default(), goal: "research this topic".into(), constraints: vec![],
            requirements: vec![DeliveryRequirement { key: "report".into(), description: "write the report".into() }],
            related_artifacts: vec![], completion,
            mandate: Mandate {
                orchestration: Default::default(), resources: vec![WorkResource::WorkArtifacts],
                actions: BTreeSet::from([WorkAction::Read, WorkAction::SaveArtifact]), features: user.features.clone(),
                budget: WorkBudget { max_model_calls: Some(20), ..Default::default() },
            },
        }
    }
    fn research_spec(&self, completion: CompletionPolicy) -> crate::work::ResearchSpec {
        crate::work::ResearchSpec {
            personal_goal: None, harness: Default::default(), coding: None, goal: "research this topic".into(),
            requirements: vec!["write the report".into()], constraints: vec![], web_origins: vec![], completion,
            directories: vec![self.dir.path().canonicalize().unwrap()],
            budget: WorkBudget { max_model_calls: Some(20), ..Default::default() },
        }
    }
    fn create(&self, policy: CompletionPolicy) -> WorkId {
        let user = self.user("research this topic");
        create_work(&self.work, &user, OperationId::new(), self.spec(&user, policy), None).unwrap().work_id
    }
    fn view(&self, id: WorkId) -> WorkView {
        match self.work.query(WorkQuery::Get(id)).unwrap() {
            WorkQueryResult::Work(v) => v,
            _ => panic!("expected work"),
        }
    }
    fn ready(&self) -> Vec<WorkView> {
        self.work
            .store
            .ready(None, 50)
            .unwrap()
            .items
            .into_iter()
            .filter_map(|s| match self.work.query(WorkQuery::Get(s.work_id)).unwrap() {
                WorkQueryResult::Work(v) if v.sources_available && v.recovery.is_empty() => Some(v),
                _ => None,
            })
            .collect()
    }
    fn command(&self, id: WorkId, action: WorkUserAction) -> WorkResult<WorkReceipt> {
        let user = self.user("explicit local command");
        self.command_as(id, &user, action)
    }
    fn command_as(&self, id: WorkId, user: &UserAuthority, action: WorkUserAction) -> WorkResult<WorkReceipt> {
        command_work(&self.work, user, id, self.view(id).revision, OperationId::new(), &action, None)
    }
    fn command_with_spec(&self, id: WorkId, user: &UserAuthority, action: WorkUserAction, spec: SpecDraft) -> WorkResult<WorkReceipt> {
        command_work(&self.work, user, id, self.view(id).revision, OperationId::new(), &action, Some(&spec))
    }
    fn internal(&self, id: WorkId, action: InternalAction) -> WorkResult<WorkReceipt> {
        self.work.internal(id, self.view(id).revision, OperationId::new(), action)
    }
    fn inputs(&self, id: WorkId) -> Vec<WorkInput> {
        match self.work.query(WorkQuery::Inputs { work_id: id, after: 0, limit: 200 }).unwrap() {
            WorkQueryResult::Inputs(p) => p.items,
            _ => panic!("expected inputs"),
        }
    }
    fn start(&self, id: WorkId) -> Round {
        if self.view(id).assignment.is_none() {
            self.internal(id, InternalAction::Assign { session_id: format!("worker-{id}"), environment_id: None }).unwrap();
        }
        let round = Round {
            binding: self.view(id).assignment.unwrap(),
            id: uuid::Uuid::new_v4().to_string(),
            inputs: self.inputs(id).into_iter().filter(|i| i.status == InputStatus::Pending).map(|i| i.sequence).take(MAX_ROUND_INPUTS).collect(),
        };
        self.internal(id, InternalAction::ReserveRound { binding: round.binding, run_id: round.id.clone(), inputs: round.inputs.clone() }).unwrap();
        let sources = self.inputs(id).into_iter().filter(|i| round.inputs.contains(&i.sequence)).map(|i| i.source).collect();
        let history = self.history(HistoryKind::Notice, Some(&round), sources, "execution input manifest");
        self.internal(id, InternalAction::DeliverInputs { binding: round.binding, run_id: round.id.clone(), history }).unwrap();
        round
    }
    fn report(&self, round: &Round, next: ReportNext, sources: Vec<RecordPin>) -> ReportDraft {
        let report = self.history(HistoryKind::AssistantMessage, Some(round), sources.clone(), "research report");
        ReportDraft { report: report.clone(), processed_inputs: round.inputs.clone(), artifacts: vec![ArtifactEvidence { requirement: "report".into(), artifact: report, evidence: sources.clone() }], new_sources: sources, next }
    }
    fn propose(&self, round: &Round, proposal: ReportDraft) -> WorkResult<WorkReceipt> {
        self.internal(round.binding.work_id, InternalAction::Report { binding: round.binding, run_id: round.id.clone(), proposal })
    }
    fn finish(&self, round: &Round, outcome: RoundOutcome) -> WorkResult<WorkReceipt> {
        let receipt = self.internal(round.binding.work_id, InternalAction::FinishRound { binding: round.binding, run_id: round.id.clone(), outcome })?;
        self.end_turn(round);
        Ok(receipt)
    }
    /// Closes the round's turn, if one is open, as the runtime closes it once
    /// the round's run ends: a session holds one open turn at a time, and the
    /// Work's next round opens its own in the same session.
    fn end_turn(&self, round: &Round) {
        use mmdb::context::{TurnMark, TurnOutcome, TurnState, TurnStatus};
        let session = format!("worker-{}", round.binding.work_id);
        let mut access = ContextAccess::new("local-user", Actor::System);
        access.session = Some(session.clone());
        access.run = Some(round.id.clone());
        let store = self.db.context(access).unwrap();
        if !matches!(store.turn(&session, &round.id).unwrap(), Some(TurnState::Open(_))) {
            return;
        }
        let input = HistoryInput {
            sources: vec![], session, topic_id: None, event_id: format!("{}:close", round.id), scope: Scope::Personal,
            kind: HistoryKind::Notice, turn: TurnMark::Close { outcome: TurnOutcome::new(TurnStatus::Completed) },
            media_type: "text/plain".into(), occurred_at_ms: 1, expected_sequence: None,
        };
        store.append_history(OperationId::new(), input, b"round ended".as_slice()).unwrap();
    }
    fn reviewable(&self, id: WorkId) -> WorkView {
        let round = self.start(id);
        self.propose(&round, self.report(&round, ReportNext::Deliver, vec![])).unwrap();
        assert_eq!(self.view(id).phase, WorkPhase::Running);
        self.finish(&round, RoundOutcome::Succeeded).unwrap();
        self.view(id)
    }
    fn accept_action(&self, view: &WorkView) -> WorkUserAction {
        WorkUserAction::Accept { cycle_no: view.cycle_no, spec_revision: view.spec.revision, delivery_version: view.current_delivery.unwrap() }
    }
    fn retract(&self, pin: RecordPin) {
        self.db.context(ContextAccess::new("local-user", Actor::User)).unwrap().retract(OperationId::new(), pin).unwrap();
    }
}

fn race2<T: Send + 'static, U: Send + 'static>(
    a: impl FnOnce() -> T + Send + 'static,
    b: impl FnOnce() -> U + Send + 'static,
) -> (T, U) {
    let barrier = Arc::new(Barrier::new(3));
    let (b1, b2) = (barrier.clone(), barrier.clone());
    let ta = std::thread::spawn(move || { b1.wait(); a() });
    let tb = std::thread::spawn(move || { b2.wait(); b() });
    barrier.wait();
    (ta.join().unwrap(), tb.join().unwrap())
}

#[test]
fn create_idempotency_concurrency_ack_recovery_and_change_cursor() {
    let f = Fixture::new();
    let user = f.user("create work");
    let op = OperationId::new();
    let spec = f.spec(&user, CompletionPolicy::HumanReview);
    f.work.store.fail_commit_ack.store(true, Ordering::SeqCst);
    assert!(matches!(create_work(&f.work, &user, op, spec.clone(), None), Err(WorkError::CommitUnknown { operation }) if operation == op));
    let created = create_work(&f.work, &user, op, spec.clone(), None).unwrap();
    f.command(created.work_id, WorkUserAction::Pause).unwrap();
    assert_eq!(create_work(&f.work, &user, op, spec.clone(), None).unwrap(), created);
    let mut different = spec.clone();
    different.completion = CompletionPolicy::OnDelivery;
    assert!(matches!(create_work(&f.work, &user, op, different, None), Err(WorkError::IdempotencyConflict)));
    assert_eq!(f.inputs(created.work_id).len(), 1);
    let before = f.view(created.work_id);
    assert_eq!(before.phase, WorkPhase::Paused);
    f.retract(user.source.clone());
    let f = f.reopen();
    assert_eq!(create_work(&f.work, &user, op, spec, None).unwrap(), created);
    assert_eq!((f.view(created.work_id).phase, f.view(created.work_id).revision), (before.phase, before.revision));

    let f2 = Fixture::new();
    let user = f2.user("one assignment");
    let op = OperationId::new();
    let spec = f2.spec(&user, CompletionPolicy::HumanReview);
    let (r0, r1) = race2(
        { let (w, u, s) = (f2.work.clone(), user.clone(), spec.clone()); move || create_work(&w, &u, op, s, None).unwrap() },
        { let w = f2.work.clone(); move || create_work(&w, &user, op, spec, None).unwrap() },
    );
    assert_eq!((r0.clone(), f2.inputs(r0.work_id).len()), (r1, 1));
    let second = f2.create(CompletionPolicy::HumanReview);
    assert_ne!(r0.work_id, second);
    let WorkQueryResult::Events(changes) = f2.work.query(WorkQuery::Changes { after: 0, limit: 200 }).unwrap() else { panic!() };
    assert_eq!(changes.items.iter().map(|e| e.change_cursor).collect::<Vec<_>>(), vec![1, 2]);
    f2.command(r0.work_id, WorkUserAction::Pause).unwrap();
    assert_eq!(f2.ready().into_iter().map(|w| w.work_id).collect::<Vec<_>>(), vec![second]);
}

#[test]
fn concurrent_commands_and_acceptance_races_have_one_winner() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let expected = f.view(id).revision;
    let (rp, ra) = race2(
        { let (w, u) = (f.work.clone(), f.user("p")); move || command_work(&w, &u, id, expected, OperationId::new(), &WorkUserAction::Pause, None) },
        { let (w, u) = (f.work.clone(), f.user("a")); move || command_work(&w, &u, id, expected, OperationId::new(), &WorkUserAction::Append { purpose: InputPurpose::Instruction }, None) },
    );
    assert_ne!(rp.is_ok(), ra.is_ok());
    assert!(matches!(rp, Err(WorkError::RevisionConflict { .. })) || matches!(ra, Err(WorkError::RevisionConflict { .. })));
    assert_eq!((f.inputs(id).len(), f.view(id).revision), (if rp.is_ok() { 1 } else { 2 }, expected + 1));
    let WorkQueryResult::Events(ev) = f.work.query(WorkQuery::Events { work_id: id, after: 0, limit: 50 }).unwrap() else { panic!() };
    assert_eq!(ev.items.len(), 2);

    let id = f.create(CompletionPolicy::HumanReview);
    let view = f.reviewable(id);
    let (acc_a, acc_b) = (f.accept_action(&view), WorkUserAction::Append { purpose: InputPurpose::Instruction });
    let rev = view.revision;
    let (ra, r_app) = race2(
        { let (w, u) = (f.work.clone(), f.user("acc")); move || command_work(&w, &u, id, rev, OperationId::new(), &acc_a, None) },
        { let (w, u) = (f.work.clone(), f.user("app")); move || command_work(&w, &u, id, rev, OperationId::new(), &acc_b, None) },
    );
    assert_ne!(ra.is_ok(), r_app.is_ok());
    assert!(matches!(ra, Err(WorkError::RevisionConflict { .. })) || matches!(r_app, Err(WorkError::RevisionConflict { .. })));
    assert_eq!((f.view(id).phase, f.view(id).pending_inputs), if ra.is_ok() { (WorkPhase::Completed, 0) } else { (WorkPhase::Queued, 1) });

    let race_id = f.create(CompletionPolicy::HumanReview);
    let rv = f.reviewable(race_id);
    let (accept_res, _) = race2(
        { let (w, u, act, rev) = (f.work.clone(), f.user("accept"), f.accept_action(&rv), rv.revision); move || command_work(&w, &u, race_id, rev, OperationId::new(), &act, None) },
        { let (db, src) = (f.db.clone(), rv.spec.authorization_source.clone()); move || db.context(ContextAccess::new("local-user", Actor::User)).unwrap().retract(OperationId::new(), src).unwrap() },
    );
    let after = f.view(race_id);
    assert!(!after.sources_available);
    match accept_res {
        Ok(_) => { assert_eq!(after.phase, WorkPhase::Completed); assert_eq!(after.revision, rv.revision + 1); }
        Err(WorkError::SourceUnavailable(_)) => { assert_eq!(after.phase, WorkPhase::NeedsRecovery); assert_eq!(after.revision, rv.revision); assert!(after.outcome.is_none()); }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn lifecycle_pause_cancel_delivery_reopen_and_follow_up_amendments() {
    let f = Fixture::new();
    let paused_id = f.create(CompletionPolicy::OnDelivery);
    let round = f.start(paused_id);
    let report = f.report(&round, ReportNext::Deliver, vec![]);
    f.command(paused_id, WorkUserAction::Pause).unwrap();
    f.command_as(paused_id, &f.user("constraint"), WorkUserAction::Append { purpose: InputPurpose::Instruction }).unwrap();
    assert!(f.view(paused_id).stop_requested);
    f.propose(&round, report).unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let pv = f.view(paused_id);
    assert_eq!((pv.phase, pv.active_run.is_none(), pv.pending_inputs, pv.current_delivery), (WorkPhase::Paused, true, 2, None));
    assert!(f.ready().iter().all(|w| w.work_id != paused_id));
    f.command(paused_id, WorkUserAction::Resume).unwrap();
    assert!(f.ready().iter().any(|w| w.work_id == paused_id));

    let cancel_id = f.create(CompletionPolicy::OnDelivery);
    let cr = f.start(cancel_id);
    let crep = f.report(&cr, ReportNext::Deliver, vec![]);
    f.command(cancel_id, WorkUserAction::Cancel).unwrap();
    f.propose(&cr, crep).unwrap();
    f.finish(&cr, RoundOutcome::Succeeded).unwrap();
    assert_eq!(f.view(cancel_id).phase, WorkPhase::EndedWithoutDelivery);
    assert!(f.view(cancel_id).active_run.is_none());
    assert!(matches!(f.command(cancel_id, WorkUserAction::Resume), Err(WorkError::Blocked(_))));
    assert!(matches!(f.command(cancel_id, WorkUserAction::Reopen { spec: None }), Err(WorkError::Blocked(_))));

    let rev_id = f.create(CompletionPolicy::HumanReview);
    let rr = f.start(rev_id);
    f.propose(&rr, f.report(&rr, ReportNext::Deliver, vec![])).unwrap();
    let submitted = f.view(rev_id);
    assert_eq!(submitted.phase, WorkPhase::Running);
    assert!(submitted.execution_sealed && submitted.pending_inputs == 1 && submitted.current_delivery.is_none());
    f.finish(&rr, RoundOutcome::Succeeded).unwrap();
    let review = f.view(rev_id);
    assert_eq!(review.phase, WorkPhase::Reviewable);
    let accept_user = f.user("accept this result");
    let op = OperationId::new();
    let action = f.accept_action(&review);
    let receipt = command_work(&f.work, &accept_user, rev_id, review.revision, op, &action, None).unwrap();
    assert_eq!(command_work(&f.work, &accept_user, rev_id, review.revision, op, &action, None).unwrap(), receipt);
    assert_eq!(f.view(rev_id).phase, WorkPhase::Completed);
    let WorkQueryResult::Cycles(cycles) = f.work.query(WorkQuery::Cycles { work_id: rev_id, after: 0, limit: 50 }).unwrap() else { panic!() };
    assert_eq!(cycles.items[0].acceptance.as_ref().unwrap().source, accept_user.source);

    let auto_id = f.create(CompletionPolicy::OnDelivery);
    let completed = f.reviewable(auto_id);
    assert_eq!(completed.phase, WorkPhase::Completed);
    let old_delivery = completed.current_delivery.unwrap();
    f.command(auto_id, WorkUserAction::Reopen { spec: None }).unwrap();
    let reopened = f.view(auto_id);
    assert_eq!((reopened.cycle_no, reopened.phase, reopened.spec.definition.mandate.budget.max_model_calls, reopened.current_delivery), (2, WorkPhase::Queued, Some(20), None));
    assert!(matches!(f.command(auto_id, WorkUserAction::Accept { cycle_no: 1, spec_revision: 1, delivery_version: old_delivery }), Err(WorkError::Invalid(_))));
    let WorkQueryResult::Cycles(cycles) = f.work.query(WorkQuery::Cycles { work_id: auto_id, after: 0, limit: 50 }).unwrap() else { panic!() };
    assert!(cycles.items.len() == 2 && matches!(cycles.items[0].outcome, Some(CycleOutcome::Completed { .. })) && cycles.items.iter().all(|c| c.acceptance.is_none()) && cycles.items[1].outcome.is_none());

    let fu_id = f.create(CompletionPolicy::HumanReview);
    let old = f.start(fu_id);
    f.finish(&old, RoundOutcome::Interrupted).unwrap();
    let amend = |rev, resume| WorkUserAction::FollowUp {
        amendment: Some(serde_json::from_value(json!({"base_spec_revision": rev})).unwrap()),
        purpose: InputPurpose::Instruction,
        resume,
        answer: None,
    };
    f.command_as(fu_id, &f.user("add detail only"), WorkUserAction::FollowUp { amendment: None, purpose: InputPurpose::Instruction, resume: false, answer: None }).unwrap();
    assert_eq!(f.view(fu_id).phase, WorkPhase::NeedsRecovery);
    let before = f.view(fu_id);
    let mut spec = before.spec.definition.clone();
    spec.mandate.budget.max_tokens = Some(300_000);
    f.command_with_spec(fu_id, &f.user("increase budget"), amend(before.spec.revision, true), spec).unwrap();
    assert_eq!((f.view(fu_id).revision, f.view(fu_id).phase, f.view(fu_id).spec.definition.mandate.budget.max_model_calls), (before.revision + 1, WorkPhase::Queued, Some(20)));
    let running = f.start(fu_id);
    let mut spec = f.view(fu_id).spec.definition.clone();
    spec.constraints.push("another constraint".into());
    let srev = f.view(fu_id).spec.revision;
    f.command_with_spec(fu_id, &f.user("add constraint"), amend(srev, true), spec).unwrap();
    assert!(f.view(fu_id).active_run.is_some());
    f.finish(&running, RoundOutcome::Interrupted).unwrap();
    assert_eq!(f.view(fu_id).phase, WorkPhase::Queued);
    let running = f.start(fu_id);
    let mut spec = f.view(fu_id).spec.definition.clone();
    spec.constraints.push("third constraint".into());
    let srev = f.view(fu_id).spec.revision;
    f.command_with_spec(fu_id, &f.user("revise then pause"), amend(srev, true), spec).unwrap();
    f.command(fu_id, WorkUserAction::Pause).unwrap();
    f.finish(&running, RoundOutcome::Interrupted).unwrap();
    assert_eq!(f.view(fu_id).phase, WorkPhase::Paused);
    f.internal(fu_id, InternalAction::RequireRecovery { reason: RecoveryReason::UnknownEffects }).unwrap();
    f.command_as(fu_id, &f.user("continue"), WorkUserAction::FollowUp { amendment: None, purpose: InputPurpose::Instruction, resume: true, answer: None }).unwrap();
    assert!(f.view(fu_id).phase == WorkPhase::NeedsRecovery && f.view(fu_id).recovery.contains(&RecoveryReason::UnknownEffects));
}

#[test]
fn stale_and_untrusted_inputs_cannot_complete_or_authorize_work() {
    let f = Fixture::new();
    let id1 = f.create(CompletionPolicy::OnDelivery);
    let r1 = f.start(id1);
    f.propose(&r1, f.report(&r1, ReportNext::Deliver, vec![])).unwrap();
    f.command_as(id1, &f.user("alternative"), WorkUserAction::Append { purpose: InputPurpose::Instruction }).unwrap();
    f.finish(&r1, RoundOutcome::Succeeded).unwrap();
    assert_eq!((f.view(id1).phase, f.view(id1).pending_inputs, f.view(id1).current_delivery), (WorkPhase::Queued, 1, None));
    assert!(matches!(f.inputs(id1)[0].status, InputStatus::Processed { .. }));

    let id2 = f.create(CompletionPolicy::OnDelivery);
    let r2 = f.start(id2);
    let old_rep = f.report(&r2, ReportNext::Deliver, vec![]);
    let user = f.user("revise scope");
    let new_spec = f.spec(&user, CompletionPolicy::HumanReview);
    f.command_with_spec(id2, &user, WorkUserAction::Revise { spec: f.research_spec(CompletionPolicy::HumanReview) }, new_spec.clone()).unwrap();
    f.propose(&r2, old_rep).unwrap();
    f.finish(&r2, RoundOutcome::Succeeded).unwrap();
    let v2 = f.view(id2);
    assert_eq!((&v2.spec.definition, v2.spec.revision, v2.pending_inputs, v2.phase, v2.current_delivery), (&new_spec, 2, 2, WorkPhase::Queued, None));

    let id3 = f.create(CompletionPolicy::HumanReview);
    let old = f.start(id3);
    let old_report = f.report(&old, ReportNext::Deliver, vec![]);
    f.finish(&old, RoundOutcome::Interrupted).unwrap();
    f.command(id3, WorkUserAction::Retry).unwrap();
    f.internal(id3, InternalAction::Assign { session_id: format!("worker-{id3}"), environment_id: None }).unwrap();
    let cur = f.start(id3);
    assert!(cur.binding.assignment_generation > old.binding.assignment_generation);
    f.propose(&old, old_report).unwrap();
    let v3 = f.view(id3);
    assert!(v3.active_run.as_deref() == Some(cur.id.as_str()) && v3.assignment == Some(cur.binding) && !v3.execution_sealed && v3.current_delivery.is_none());
    let WorkQueryResult::Events(ev) = f.work.query(WorkQuery::Events { work_id: id3, after: 0, limit: 200 }).unwrap() else { panic!() };
    let last = ev.items.last().unwrap();
    assert_eq!((last.kind.clone(), last.assignment, last.run_id.as_deref()), (WorkEventKind::ReportProposed, Some(old.binding), Some(old.id.as_str())));

    let forged_pin = f.history(HistoryKind::AssistantMessage, None, vec![], "forged");
    let forged = UserAuthority::from_local_input(forged_pin, FeatureSnapshot::default());
    assert!(matches!(create_work(&f.work, &forged, OperationId::new(), f.spec(&forged, CompletionPolicy::OnDelivery), None), Err(WorkError::Unauthorized)));
    assert!(matches!(f.command_as(id3, &forged, WorkUserAction::Append { purpose: InputPurpose::Instruction }), Err(WorkError::Unauthorized)));
    let u = f.user("reference");
    assert!(matches!(f.command_as(id3, &u, WorkUserAction::Append { purpose: InputPurpose::Answer }), Err(WorkError::Unauthorized)));
    f.command_as(id3, &u, WorkUserAction::Append { purpose: InputPurpose::Material }).unwrap();
    assert_eq!(f.view(id3).spec.revision, 1);
    let bad_write = f.db.context(ContextAccess::new("local-user", Actor::Assistant)).unwrap().append_history(
        OperationId::new(),
        HistoryInput { sources: vec![], session: "forged".into(), topic_id: None, event_id: "not-a-user".into(), scope: Scope::Personal, kind: HistoryKind::UserMessage, turn: mmdb::context::TurnMark::once(mmdb::context::TurnKind::Notice), media_type: "text/plain".into(), occurred_at_ms: 1, expected_sequence: None },
        b"forged".as_slice(),
    );
    assert!(matches!(bad_write, Err(mmdb::context::ContextError::AccessDenied)));

    let id4 = f.create(CompletionPolicy::HumanReview);
    let r4 = f.start(id4);
    f.propose(&r4, f.report(&r4, ReportNext::NeedDecision { child: None, question: "pick one".into(), choices: vec![] }, vec![])).unwrap();
    f.finish(&r4, RoundOutcome::Succeeded).unwrap();
    let waiting = f.view(id4);
    assert_eq!(waiting.phase, WorkPhase::NeedsAnswer);
    f.command(id4, WorkUserAction::Pause).unwrap();
    let answer = WorkUserAction::Answer { attention: waiting.attention.unwrap(), expected_attention_revision: 1 };
    f.command(id4, answer.clone()).unwrap();
    assert_eq!((f.view(id4).phase, f.view(id4).pending_inputs), (WorkPhase::Paused, 1));
    assert!(matches!(f.command(id4, answer), Err(WorkError::NotFound)));
    assert_eq!(f.inputs(id4).last().unwrap().purpose, InputPurpose::Answer);
}

#[test]
fn source_loss_unknown_effects_and_no_progress_block_ready_work() {
    let f = Fixture::new();
    let rej_id = f.create(CompletionPolicy::HumanReview);
    let rev = f.reviewable(rej_id);
    f.retract(rev.spec.authorization_source.clone());
    assert!(matches!(f.command(rej_id, f.accept_action(&rev)), Err(WorkError::SourceUnavailable(_))));
    assert_eq!((f.view(rej_id).revision, f.view(rej_id).phase), (rev.revision, WorkPhase::NeedsRecovery));

    let acc_id = f.create(CompletionPolicy::HumanReview);
    let rev2 = f.reviewable(acc_id);
    f.command(acc_id, f.accept_action(&rev2)).unwrap();
    let acc = f.view(acc_id);
    f.retract(rev2.spec.authorization_source);
    let after = f.view(acc_id);
    assert_eq!((after.phase, after.revision, &after.outcome, after.sources_available), (WorkPhase::Completed, acc.revision, &acc.outcome, false));

    let rep_id = f.create(CompletionPolicy::OnDelivery);
    let rr = f.start(rep_id);
    let rep = f.report(&rr, ReportNext::Deliver, vec![]);
    f.propose(&rr, rep.clone()).unwrap();
    f.retract(rep.report);
    f.finish(&rr, RoundOutcome::Succeeded).unwrap();
    let rv = f.view(rep_id);
    assert!(rv.active_run.is_none() && rv.current_delivery.is_none() && rv.recovery.contains(&RecoveryReason::SourceUnavailable) && rv.pending_inputs == 1);

    let unk_id = f.create(CompletionPolicy::HumanReview);
    let ur = f.start(unk_id);
    f.finish(&ur, RoundOutcome::EffectUnknown).unwrap();
    for action in [WorkUserAction::Pause, WorkUserAction::Resume, WorkUserAction::Retry] {
        f.command(unk_id, action).unwrap();
    }
    assert!(f.view(unk_id).phase == WorkPhase::NeedsRecovery && f.view(unk_id).recovery.contains(&RecoveryReason::UnknownEffects));

    let np_id = f.create(CompletionPolicy::HumanReview);
    let source = f.history(HistoryKind::Notice, None, vec![], "ref");
    let first = f.start(np_id);
    let mut r_np1 = f.report(&first, ReportNext::Continue { next_action: "read".into() }, vec![source.clone()]);
    r_np1.artifacts.clear();
    f.propose(&first, r_np1).unwrap();
    f.finish(&first, RoundOutcome::Succeeded).unwrap();
    let second = f.start(np_id);
    assert!(second.inputs.is_empty());
    let mut r_np2 = f.report(&second, ReportNext::Continue { next_action: "same".into() }, vec![source]);
    r_np2.artifacts.clear();
    f.propose(&second, r_np2).unwrap();
    f.finish(&second, RoundOutcome::Succeeded).unwrap();
    assert!(f.view(np_id).recovery.contains(&RecoveryReason::NoProgress));
    assert!(f.ready().iter().all(|w| w.work_id != np_id));
}

#[test]
fn storage_preflight_pagination_and_live_list_filtering() {
    let f = Fixture::new();
    let withdrawn = f.create(CompletionPolicy::HumanReview);
    f.retract(f.view(withdrawn).spec.authorization_source);
    let queued = f.create(CompletionPolicy::HumanReview);
    for _ in 0..3 {
        f.command(queued, WorkUserAction::Pause).unwrap();
        assert!(f.ready().is_empty());
        f.command(queued, WorkUserAction::Resume).unwrap();
        assert_eq!(f.ready().len(), 1);
    }
    let mut after_ev = 0;
    let mut events = vec![];
    loop {
        let WorkQueryResult::Events(p) = f.work.query(WorkQuery::Events { work_id: queued, after: after_ev, limit: 2 }).unwrap() else { panic!() };
        events.extend(p.items);
        match p.next { Some(n) => after_ev = n, None => break }
    }
    assert_eq!(events.iter().map(|e| e.sequence).collect::<Vec<_>>(), (1..=7).collect::<Vec<_>>());
    assert!(matches!(f.work.query(WorkQuery::List { phase: None, after: None, limit: 201 }), Err(WorkError::LimitExceeded)));
    assert!(matches!(f.work.query(WorkQuery::List { phase: None, after: Some("invalid!".into()), limit: 1 }), Err(WorkError::Invalid(_))));

    let mut after = None;
    let mut recovered = Vec::new();
    let mut saw_empty = false;
    loop {
        let WorkQueryResult::List(p) = f.work.query(WorkQuery::List { phase: Some(WorkPhase::NeedsRecovery), after, limit: 1 }).unwrap() else { panic!() };
        if let Some(cursor) = &p.next {
            saw_empty |= p.items.is_empty();
            assert!(matches!(f.work.query(WorkQuery::List { phase: Some(WorkPhase::Queued), after: Some(cursor.clone()), limit: 1 }), Err(WorkError::Invalid(_))));
        }
        recovered.extend(p.items);
        match p.next { Some(c) => after = Some(c), None => break }
    }
    assert!(saw_empty && recovered.len() == 1 && recovered[0].work_id == withdrawn);
    let WorkQueryResult::List(qp) = f.work.query(WorkQuery::List { phase: Some(WorkPhase::Queued), after: None, limit: 50 }).unwrap() else { panic!() };
    assert_eq!(qp.items.len(), 1);
    assert_eq!(qp.items[0].work_id, queued);

    let temp = tempfile::tempdir().unwrap();
    let state = RuntimeStore::open(temp.path()).unwrap();
    super::validate_existing_storage(state.state()).unwrap();
    assert!(state.state().get(super::store::NAMESPACE, "meta/schema").unwrap().is_none());
    state.state().put(super::store::NAMESPACE, "work/orphan/current", json!({"unrecognized": true})).unwrap();
    assert!(matches!(super::validate_existing_storage(state.state()), Err(WorkError::Corrupt(_))));
    state.state().apply(super::store::NAMESPACE, vec![mmdb::StateMutation::Delete { key: b"work/orphan/current".to_vec(), expected_revision: Some(1) }]).unwrap();
    assert!(matches!(super::validate_existing_storage(state.state()), Err(WorkError::Corrupt(_))));

    assert!(matches!(open_runtime(f.dir.path(), f.runtime.clone(), f.db.clone(), "someone-else"), Err(WorkError::Unauthorized)));
    f.runtime.shared_state().put(super::store::NAMESPACE, "meta/schema", json!({"version": u32::MAX, "owner": "local-user"})).unwrap();
    assert!(matches!(open_runtime(f.dir.path(), f.runtime.clone(), f.db.clone(), "local-user"), Err(WorkError::UnsupportedSchema(4_294_967_295))));
}

#[path = "execution_tests.rs"]
mod execution_tests;
#[cfg(feature = "feature-work")]
#[path = "integration_tests.rs"]
mod integration_tests;
#[cfg(feature = "feature-work")]
#[path = "intake_tests.rs"]
mod intake_tests;

#[test]
fn an_unfinished_work_names_the_chat_session_that_authorized_it() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::OnDelivery);
    assert_eq!(f.work.unfinished_authorized_by("front").unwrap(), [id]);
    assert!(f.work.unfinished_authorized_by("elsewhere").unwrap().is_empty());
    f.command(id, WorkUserAction::Cancel).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::EndedWithoutDelivery);
    assert!(f.work.unfinished_authorized_by("front").unwrap().is_empty());
}

/// Work asks for a graph's decision outside a round only while it is ready
/// for a round: not paused, waiting on no other question, no round running.
/// The question waits for the owner as a round's would.
#[test]
fn a_child_decision_is_asked_only_of_a_work_ready_for_a_round() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let child = ChildDecision {
        run_id: "wg-step".into(),
        plan_revision: 1,
        execution_id: "step-1".into(),
        reason: miumiu_contracts::graph::model::GraphSuspensionReason::EffectUnknown,
    };
    let ask = || InternalAction::AskChildDecision {
        child: child.clone(),
        question: "did the step happen?".into(),
        choices: vec!["确认已发生".into(), "确认未发生".into()],
    };
    f.command(id, WorkUserAction::Pause).unwrap();
    assert!(matches!(f.internal(id, ask()), Err(WorkError::Blocked(_))));
    f.command(id, WorkUserAction::Resume).unwrap();
    let round = f.start(id);
    assert!(matches!(f.internal(id, ask()), Err(WorkError::Blocked(_))));
    f.finish(&round, RoundOutcome::Interrupted).unwrap();
    f.command(id, WorkUserAction::Retry).unwrap();

    f.internal(id, ask()).unwrap();
    let view = f.view(id);
    assert_eq!(view.phase, WorkPhase::NeedsAnswer);
    let WorkQueryResult::Attention(page) = f.work.query(WorkQuery::Attention { work_id: id, after: 0, limit: 8 }).unwrap() else { panic!() };
    let asked = &page.items[0];
    assert_eq!((asked.id, asked.child.as_ref(), asked.question.as_str(), asked.status.clone()), (view.attention.unwrap(), Some(&child), "did the step happen?", AttentionStatus::Pending));
    assert_eq!(asked.spec_revision, view.spec.revision);
    assert!(matches!(f.internal(id, ask()), Err(WorkError::Blocked(_))), "it already asks");
}
