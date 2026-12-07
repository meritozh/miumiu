use super::*;
use crate::{daemon::testing::human_turn, features::FeatureScopeId, runtime::context::ContextCoordinator, tools::{registry::ToolRegistry, types::*}, work::{front_tools, intake::*, *}};
use std::sync::atomic::Ordering;

fn setup(f: &Fixture) -> (Arc<WorkRuntime>, Arc<ContextCoordinator>, Arc<WorkIntake>) {
    let runtime = super::integration_tests::runtime(f);
    let context = ContextCoordinator::new(f.db.clone(), f.runtime.clone()).unwrap();
    let intake = WorkIntake::new(runtime.clone(), context.clone());
    (runtime, context, intake)
}
fn creation(f: &Fixture, goal: &str) -> IntakeItem {
    let mut spec = super::integration_tests::create_request(f).spec;
    spec.goal = goal.into();
    IntakeItem { basis: format!("The human explicitly assigned {goal}"), action: IntakeAction::Create { spec, related_work: None, related_artifacts: vec![] }, work_id: None, expected_revision: None }
}
fn item(f: &Fixture, work: WorkId, action: IntakeAction) -> IntakeItem {
    IntakeItem { basis: "Current human instruction".into(), work_id: Some(work), expected_revision: Some(f.view(work).revision), action }
}
fn success(outcome: &IntakeOutcome) -> WorkReceipt {
    match outcome { IntakeOutcome::Succeeded { receipt, .. } => receipt.clone(), other => panic!("{other:?}") }
}
fn total(f: &Fixture) -> usize {
    match f.work.query(WorkQuery::List { phase: None, after: None, limit: 50 }).unwrap() {
        WorkQueryResult::List(p) => p.items.len(),
        _ => unreachable!(),
    }
}
async fn human(ctx: &Arc<ContextCoordinator>, text: &str) -> crate::daemon::testing::TestHumanTurn {
    human_turn(ctx, "front", text, &integration_tests::features(), FeatureScopeId::GLOBAL).await
}

#[tokio::test]
async fn one_message_freezes_partial_receipts_and_repairs_without_resubmitting() {
    let f = Fixture::new();
    let (rt, context, intake) = setup(&f);
    let existing = f.create(CompletionPolicy::HumanReview);
    let prior_human = context.history("front", 0, 100).await.unwrap().entries.iter().filter(|e| e.history.as_ref().is_some_and(|h| h.kind == HistoryKind::UserMessage)).count();
    let dir = f.dir.path().canonicalize().unwrap();
    let h = human(&context, &format!("Create alpha and beta from directory `{}`, and pause the old task.", dir.display())).await;
    let handle = h.turn.user_turn().unwrap();
    let mut bad = item(&f, existing, IntakeAction::Pause);
    bad.expected_revision = Some(999);
    let proposal = IntakeProposal { items: vec![creation(&f, "alpha"), bad, creation(&f, "beta")] };
    let first = intake.submit(handle, proposal.clone()).await.unwrap();
    assert!(matches!(&first[1], IntakeOutcome::Failed { .. }) && total(&f) == 3);
    let (alpha, beta) = (success(&first[0]), success(&first[2]));
    let replay = intake.submit(handle, proposal.clone()).await.unwrap();
    assert_eq!((&alpha, &beta), (&success(&replay[0]), &success(&replay[2])));
    let mut changed = proposal;
    changed.items[0].basis.push('!');
    assert!(intake.submit(handle, changed).await.unwrap_err().to_string().contains("different proposal") && total(&f) == 3);
    let view = f.view(alpha.work_id);
    assert!(view.spec.authorization_source == *handle.original() && f.inputs(alpha.work_id)[0].source == *handle.original() && !view.spec.definition.goal.trim().is_empty());
    assert_eq!(context.history("front", 0, 100).await.unwrap().entries.iter().filter(|e| e.history.as_ref().is_some_and(|h| h.kind == HistoryKind::UserMessage)).count(), prior_human + 1);
    drop((h, intake, rt));

    let f2 = Fixture::new();
    let (rt2, ctx2, intake2) = setup(&f2);
    let h2 = human(&ctx2, &format!("Create alpha and beta using directory `{}`.", f2.dir.path().canonicalize().unwrap().display())).await;
    let handle2 = h2.turn.user_turn().unwrap().clone();
    intake2.fail_after_command.store(true, Ordering::SeqCst);
    assert!(intake2.submit(&handle2, IntakeProposal { items: vec![creation(&f2, "alpha"), creation(&f2, "beta")] }).await.is_err());
    assert_eq!(total(&f2), 1);
    drop((h2, intake2));
    let repaired = WorkIntake::new(rt2, ctx2.clone());
    repaired.repair_session("front").await.unwrap();
    let receipts = repaired.receipts("front", handle2.message_id()).await.unwrap();
    assert!(matches!(receipts[0], IntakeOutcome::Succeeded { .. }) && matches!(receipts[1], IntakeOutcome::NotSubmitted { .. }) && total(&f2) == 1);
    assert!(ctx2.conversation("front").await.unwrap().iter().flat_map(|t| &t.items).any(|i| matches!(&i.content, crate::runtime::conversation::ConversationItemContent::Notice { text, .. } if text.contains("已受理工作"))));
}

#[tokio::test]
async fn incremental_follow_up_amendments_and_versioned_answers_preserve_contracts() {
    let f = Fixture::new();
    let (_rt, context, intake) = setup(&f);
    let dir = f.dir.path().canonicalize().unwrap();
    let h = human(&context, &format!("Research alpha using `{}`, wait.", dir.display())).await;
    let id = success(&intake.submit(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![creation(&f, "alpha")] }).await.unwrap()[0]).work_id;
    let h = human(&context, "Pause it.").await;
    intake.submit(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![item(&f, id, IntakeAction::Pause)] }).await.unwrap();
    let before = f.view(id);
    let a1: SpecAmendment = serde_json::from_value(json!({"base_spec_revision": before.spec.revision, "constraints": [{"kind":"add","text":"Use verifiable evidence"}]})).unwrap();
    let h = human(&context, "Add constraint.").await;
    intake.submit(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![item(&f, id, IntakeAction::FollowUp { amendment: Some(a1), purpose: InputPurpose::Instruction, resume: false, answer: None })] }).await.unwrap();
    let after = f.view(id);
    assert!(after.phase == WorkPhase::Paused && after.spec.definition.mandate == before.spec.definition.mandate && after.spec.definition.requirements == before.spec.definition.requirements && after.spec.definition.constraints.len() == 1);
    let a2: SpecAmendment = serde_json::from_value(json!({"base_spec_revision": after.spec.revision, "goal": "Compare alpha and beta", "max_model_calls": {"kind": "clear"}})).unwrap();
    let h = human(&context, "Expand and continue.").await;
    let r = success(&intake.submit(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![item(&f, id, IntakeAction::FollowUp { amendment: Some(a2), purpose: InputPurpose::Instruction, resume: true, answer: None })] }).await.unwrap()[0]);
    let up = f.view(id);
    assert!(r.revision == after.revision + 1 && up.pause.is_none() && up.spec.definition.mandate.budget.max_model_calls.is_none() && up.spec.definition.constraints == after.spec.definition.constraints);

    let qid = f.create(CompletionPolicy::HumanReview);
    let round = f.start(qid);
    f.propose(&round, f.report(&round, ReportNext::NeedDecision { child: None, question: "First or second?".into(), choices: vec![] }, vec![])).unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    f.command(qid, WorkUserAction::Pause).unwrap();
    let qbefore = f.view(qid);
    let WorkQueryResult::Attention(ap) = f.work.query(WorkQuery::Attention { work_id: qid, after: 0, limit: 10 }).unwrap() else { unreachable!() };
    let q = ap.items.last().unwrap();
    let version = AttentionVersion { attention: q.id, revision: q.revision };
    let h = human(&context, "Show pending question.").await;
    intake.present_query(h.turn.user_turn().unwrap(), "question-before-reply", &qbefore, "First or second?".into(), Some(version.clone())).await.unwrap();
    drop(h);
    let h = human(&context, "Second one.").await;
    success(&intake.submit(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![item(&f, qid, IntakeAction::FollowUp { amendment: None, purpose: InputPurpose::Instruction, resume: false, answer: Some(version) })] }).await.unwrap()[0]);
    let qafter = f.view(qid);
    assert!(qafter.phase == WorkPhase::Paused && qafter.active_run.is_none() && qafter.revision == qbefore.revision + 1 && f.inputs(qid).last().unwrap().source == *h.turn.user_turn().unwrap().original());
}

struct Relay;
#[async_trait::async_trait]
impl ToolHandler for Relay {
    async fn execute(&self, input: &serde_json::Value, ctx: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::to_value(ctx.tool_snapshot().unwrap().execute("work_intake", input, ctx).await?)?)
    }
}

#[tokio::test]
async fn frontend_dispatch_guards_and_ambiguous_or_withdrawn_denials() {
    let f = Fixture::new();
    let (_rt, context, intake) = setup(&f);
    let features = integration_tests::features();
    let reg = ToolRegistry::new();
    let mut regs: Vec<_> = front_tools::tools(intake).into_iter().map(|t| reg.register_scoped(FeatureScopeId::GLOBAL, t).unwrap()).collect();
    assert!(reg.snapshot_for_user(FeatureScopeId::GLOBAL, &features, None).list_tools().is_empty());
    let mut relay = front_tools::tools(WorkIntake::new(integration_tests::runtime(&f), context.clone())).remove(0);
    relay.name = "relay".into();
    relay.handler = Arc::new(Relay);
    regs.push(reg.register_scoped(FeatureScopeId::GLOBAL, relay).unwrap());
    assert_eq!(reg.snapshot(FeatureScopeId::GLOBAL, &features).list_tools().len(), 1);
    let h = human(&context, &format!("Create alpha in `{}`.", f.dir.path().canonicalize().unwrap().display())).await;
    let handle = h.turn.user_turn().unwrap().clone();
    let snap = reg.snapshot_for_user(FeatureScopeId::GLOBAL, &features, Some(&handle));
    let mut ctx = ToolInvocationContext::global(&features).with_run(handle.run().clone());
    ctx.user_turn = Some(handle.clone());
    let input = serde_json::to_value(IntakeProposal { items: vec![creation(&f, "alpha")] }).unwrap();
    let nested = snap.execute("relay", &input, &ctx).await.unwrap();
    assert!(nested.success && nested.output["outcome"] == "rejectedBeforeDispatch" && total(&f) == 0);
    let bare = ToolInvocationContext::global(&features).with_run(handle.run().clone());
    assert!(!snap.execute("work_intake", &input, &bare).await.unwrap().success);
    h.aborted.store(true, Ordering::SeqCst);
    assert!(!snap.execute("work_intake", &input, &ctx).await.unwrap().success);
    h.aborted.store(false, Ordering::SeqCst);
    drop(h);
    assert!(!snap.execute("work_intake", &input, &ctx).await.unwrap().success && total(&f) == 0);

    let f2 = Fixture::new();
    let (_rt2, ctx2, intake2) = setup(&f2);
    let h2 = human(&ctx2, &format!("Create independent alpha and beta in `{}`.", f2.dir.path().canonicalize().unwrap().display())).await;
    let out = intake2.submit(h2.turn.user_turn().unwrap(), IntakeProposal { items: vec![creation(&f2, "alpha"), creation(&f2, "beta")] }).await.unwrap();
    let (alpha, beta) = (success(&out[0]).work_id, success(&out[1]).work_id);
    let h3 = human(&ctx2, "Pause it.").await;
    let h3_handle = h3.turn.user_turn().unwrap();
    assert_eq!(intake2.basis(h3_handle).unwrap().associated.len(), 2);
    let mut amb = item(&f2, alpha, IntakeAction::Pause);
    amb.work_id = None;
    assert!(intake2.submit(h3_handle, IntakeProposal { items: vec![amb] }).await.is_err());
    let before = f2.view(alpha).revision;
    f2.retract(h3_handle.original().clone());
    assert!(intake2.submit(h3_handle, IntakeProposal { items: vec![item(&f2, alpha, IntakeAction::Pause)] }).await.is_err());
    assert_eq!((f2.view(alpha).revision, f2.view(beta).phase), (before, WorkPhase::Queued));
}

#[tokio::test]
async fn queried_delivery_guard_and_clear_undo_invalidate_dialogue() {
    let f = Fixture::new();
    let (_rt, context, intake) = setup(&f);
    let id = f.create(CompletionPolicy::HumanReview);
    let first = f.reviewable(id);
    let h = human(&context, "Show report.").await;
    intake.present_query(h.turn.user_turn().unwrap(), "show-old", &first, "Old v1".into(), None).await.unwrap();
    drop(h);
    f.command_as(id, &f.user("new"), WorkUserAction::Append { purpose: InputPurpose::Material }).unwrap();
    let second = f.reviewable(id);
    assert_ne!(first.current_delivery, second.current_delivery);
    let h = human(&context, "Accept it.").await;
    let handle = h.turn.user_turn().unwrap();
    let _ = intake.basis(handle).unwrap();
    intake.present_query(handle, "show-new", &second, "New v2".into(), None).await.unwrap();
    let accept = |v: &WorkView| IntakeAction::Accept { cycle_no: v.cycle_no, spec_revision: v.spec.revision, delivery_version: v.current_delivery.unwrap() };
    assert!(intake.submit(handle, IntakeProposal { items: vec![item(&f, id, accept(&second))] }).await.is_err());
    let old = intake.submit(handle, IntakeProposal { items: vec![item(&f, id, accept(&first))] }).await.unwrap();
    assert!(matches!(old[0], IntakeOutcome::Failed { .. }) && f.view(id).phase != WorkPhase::Completed);
    let h = human(&context, "Accept v2.").await;
    success(&intake.submit(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![item(&f, id, accept(&second))] }).await.unwrap()[0]);
    let completed = f.view(id);
    assert_eq!(completed.phase, WorkPhase::Completed);
    let h = human(&context, "Explain.").await;
    intake.present_query(h.turn.user_turn().unwrap(), "completed", &completed, "Done".into(), None).await.unwrap();
    assert!(f.view(id).revision == completed.revision && f.view(id).active_run.is_none());
    let h = human(&context, "Continue.").await;
    success(&intake.submit(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![item(&f, id, IntakeAction::FollowUp { amendment: None, purpose: InputPurpose::Instruction, resume: true, answer: None })] }).await.unwrap()[0]);
    assert_eq!(f.view(id).cycle_no, completed.cycle_no + 1);

    let f2 = Fixture::new();
    let (_rt2, ctx2, intake2) = setup(&f2);
    let h2 = human(&ctx2, &format!("Create alpha in `{}`.", f2.dir.path().canonicalize().unwrap().display())).await;
    let handle2 = h2.turn.user_turn().unwrap().clone();
    let prop = IntakeProposal { items: vec![creation(&f2, "alpha")] };
    let created = success(&intake2.submit(&handle2, prop.clone()).await.unwrap()[0]).work_id;
    ctx2.clear_session_view("front").await.unwrap();
    assert!(intake2.submit(&handle2, prop).await.is_err());
    intake2.repair_session("front").await.unwrap();
    assert!(ctx2.conversation("front").await.unwrap().is_empty());
    let h3 = human(&ctx2, "Pause it.").await;
    let basis = intake2.basis(h3.turn.user_turn().unwrap()).unwrap();
    assert!(basis.associated.is_empty() && basis.presented.is_empty());
    let before = f2.view(created);
    intake2.present_query(h3.turn.user_turn().unwrap(), "after-clear", &before, "Details".into(), None).await.unwrap();
    ctx2.set_disposition("front", &h3.turn.run.run_id, crate::runtime::conversation::ConversationDisposition::Undone).await.unwrap();
    assert!(h3.turn.user_turn().unwrap().validate(FeatureScopeId::GLOBAL, Some(&h3.turn.run)).await.is_err());
    let h4 = human(&ctx2, "Accept it.").await;
    assert!(intake2.basis(h4.turn.user_turn().unwrap()).unwrap().presented.is_empty() && f2.view(created).revision == before.revision && total(&f2) == 1);
}
