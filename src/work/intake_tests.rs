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
        Ok(serde_json::to_value(ctx.tool_snapshot().unwrap().execute("work_intake", input, ctx).await)?)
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
    // Reading Work asks nothing; taking in an action writes only Work's own record.
    let declared: Vec<_> = front_tools::tools(WorkIntake::new(integration_tests::runtime(&f), context.clone()))
        .into_iter()
        .map(|tool| (tool.name, tool.effect.approval))
        .collect();
    use crate::tools::types::ApprovalClass;
    assert_eq!(declared, [("work_query".to_string(), ApprovalClass::Command), ("work_intake".to_string(), ApprovalClass::Internal)]);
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
    let nested = snap.execute("relay", &input, &ctx).await;
    assert!(nested.success && nested.output["outcome"] == "rejectedBeforeDispatch" && total(&f) == 0);
    let bare = ToolInvocationContext::global(&features).with_run(handle.run().clone());
    assert!(!snap.execute("work_intake", &input, &bare).await.success);
    h.aborted.store(true, Ordering::SeqCst);
    assert!(!snap.execute("work_intake", &input, &ctx).await.success);
    h.aborted.store(false, Ordering::SeqCst);
    drop(h);
    assert!(!snap.execute("work_intake", &input, &ctx).await.success && total(&f) == 0);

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

#[tokio::test]
async fn multi_topic_work_dialogue_v2_preserves_sibling_associations_and_busy_return_notices() {
    use crate::daemon::testing::human_turn_with_topic;
    use miumiu_contracts::topic::{TopicRouteSource, TopicStatus};

    let f = Fixture::new();
    let (_rt, context, intake) = setup(&f);
    let topics = crate::runtime::topic::TopicRegistry::new(f.runtime.shared_state());
    context.attach_topics(topics.clone());
    let features = integration_tests::features();
    let dir = f.dir.path().canonicalize().unwrap();

    let topic_a = topics
        .create_topic("front", "Research A".into(), None, None, TopicRouteSource::ColdStart)
        .unwrap();
    let topic_b = topics
        .create_topic("front", "Research B".into(), None, None, TopicRouteSource::ModelRouter)
        .unwrap();

    // Create Work A in Topic A.
    let ha1 = human_turn_with_topic(
        &context,
        "front",
        Some(topic_a.topic_id),
        &format!("Research topic A in `{}`", dir.display()),
        &features,
        FeatureScopeId::GLOBAL,
    )
    .await;
    let work_a = success(
        &intake
            .submit(
                ha1.turn.user_turn().unwrap(),
                IntakeProposal {
                    items: vec![creation(&f, "alpha-in-a")],
                },
            )
            .await
            .unwrap()[0],
    )
    .work_id;
    drop(ha1);

    // Create Work B in Topic B.
    let hb1 = human_turn_with_topic(
        &context,
        "front",
        Some(topic_b.topic_id),
        &format!("Research topic B in `{}`", dir.display()),
        &features,
        FeatureScopeId::GLOBAL,
    )
    .await;
    let work_b = success(
        &intake
            .submit(
                hb1.turn.user_turn().unwrap(),
                IntakeProposal {
                    items: vec![creation(&f, "beta-in-b")],
                },
            )
            .await
            .unwrap()[0],
    )
    .work_id;
    drop(hb1);

    // Both topics retain their own linked_works and isolated DialogueBasis associations.
    assert_eq!(
        topics.get_topic("front", topic_a.topic_id).unwrap().unwrap().linked_works,
        vec![work_a]
    );
    assert_eq!(
        topics.get_topic("front", topic_b.topic_id).unwrap().unwrap().linked_works,
        vec![work_b]
    );

    let ha2 = human_turn_with_topic(
        &context,
        "front",
        Some(topic_a.topic_id),
        "Check topic A",
        &features,
        FeatureScopeId::GLOBAL,
    )
    .await;
    assert_eq!(intake.basis(ha2.turn.user_turn().unwrap()).unwrap().associated, vec![work_a]);
    drop(ha2);

    let hb2 = human_turn_with_topic(
        &context,
        "front",
        Some(topic_b.topic_id),
        "Check topic B",
        &features,
        FeatureScopeId::GLOBAL,
    )
    .await;
    assert_eq!(intake.basis(hb2.turn.user_turn().unwrap()).unwrap().associated, vec![work_b]);
    drop(hb2);

    // Transition Work A into NeedsAnswer while the session is BUSY on Topic B:
    // Topic A's pending_attention updates immediately, while Notice delivery is deferred.
    let round_a = f.start(work_a);
    f.propose(
        &round_a,
        f.report(
            &round_a,
            ReportNext::NeedDecision {
                child: None,
                question: "Pick option 1 or 2?".into(),
                choices: vec!["1".into(), "2".into()],
            },
            vec![],
        ),
    )
    .unwrap();
    f.finish(&round_a, RoundOutcome::Succeeded).unwrap();
    assert_eq!(f.view(work_a).phase, WorkPhase::NeedsAnswer);

    let count_before_busy = context.conversation("front").await.unwrap().len();
    assert!(!intake.notify_work_state(work_a, true).await.unwrap());
    let rec_a = topics.get_topic("front", topic_a.topic_id).unwrap().unwrap();
    assert_eq!(rec_a.status, TopicStatus::WaitingUser);
    assert_eq!(
        rec_a.pending_attention.as_ref().and_then(|a| a.work_id),
        Some(work_a)
    );
    assert_eq!(
        rec_a.pending_attention.as_ref().map(|a| a.prompt.as_str()),
        Some("Pick option 1 or 2?")
    );
    // Deferred notice did not interrupt the busy session.
    assert_eq!(context.conversation("front").await.unwrap().len(), count_before_busy);

    // Once the active turn finishes, flushing delivers the topic-tagged Notice and records PresentedWork.
    assert_eq!(intake.flush_pending_notices("front").await.unwrap(), 1);
    let turns_after_flush = context.conversation("front").await.unwrap();
    let notice_turn = turns_after_flush
        .iter()
        .rev()
        .find(|t| t.topic_id == Some(topic_a.topic_id) && t.run_id.starts_with("work-return-"))
        .expect("deferred work return notice should be present");
    assert_eq!(
        topics.lookup_item_topic("front", &notice_turn.items[0].item_id).unwrap(),
        Some(topic_a.topic_id)
    );

    // User can now answer Work A using the presented AttentionVersion (exact version check passes!).
    let expected_att = rec_a.pending_attention.unwrap().attention_version.unwrap();
    let ha3 = human_turn_with_topic(
        &context,
        "front",
        Some(topic_a.topic_id),
        "Go with option 2.",
        &features,
        FeatureScopeId::GLOBAL,
    )
    .await;
    let ans = intake
        .submit(
            ha3.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![IntakeItem {
                    basis: "User answered the presented question".into(),
                    work_id: None, // implicitly resolves to work_a in Topic A!
                    expected_revision: Some(f.view(work_a).revision),
                    action: IntakeAction::FollowUp {
                        amendment: None,
                        purpose: InputPurpose::Instruction,
                        resume: false,
                        answer: Some(expected_att),
                    },
                }],
            },
        )
        .await
        .unwrap();
    assert!(matches!(ans[0], IntakeOutcome::Succeeded { .. }));
    drop(ha3);

    // Transition Work B into Reviewable while session is IDLE -> immediate delivery!
    let round_b = f.start(work_b);
    let mut rep_b = f.report(&round_b, ReportNext::Deliver, vec![]);
    rep_b.artifacts[0].requirement = f.view(work_b).spec.definition.requirements[0].key.clone();
    f.propose(&round_b, rep_b).unwrap();
    f.finish(&round_b, RoundOutcome::Succeeded).unwrap();
    assert_eq!(f.view(work_b).phase, WorkPhase::Reviewable);
    assert!(intake.notify_work_state(work_b, false).await.unwrap());
    let rec_b = topics.get_topic("front", topic_b.topic_id).unwrap().unwrap();
    assert_eq!(rec_b.status, TopicStatus::WaitingUser);
    assert_eq!(
        rec_b.pending_attention.as_ref().and_then(|a| a.delivery_version),
        f.view(work_b).current_delivery
    );
    let turns_after_idle = context.conversation("front").await.unwrap();
    assert!(turns_after_idle
        .iter()
        .any(|t| t.topic_id == Some(topic_b.topic_id) && t.run_id.starts_with("work-return-")));

    // Transition Work B into NeedsRecovery -> updates pending_attention with recovery notice.
    f.internal(
        work_b,
        InternalAction::RequireRecovery {
            reason: RecoveryReason::AwaitingResume,
        },
    )
    .unwrap();
    assert_eq!(f.view(work_b).phase, WorkPhase::NeedsRecovery);
    assert!(intake.notify_work_state(work_b, false).await.unwrap());
    let rec_b_recovery = topics.get_topic("front", topic_b.topic_id).unwrap().unwrap();
    assert_eq!(rec_b_recovery.status, TopicStatus::WaitingUser);
    assert!(rec_b_recovery
        .pending_attention
        .as_ref()
        .is_some_and(|a| a.prompt.contains("needs recovery")));
}

#[tokio::test]
async fn busy_to_idle_handoff_never_strands_deferred_work_return_notices() {
    use crate::daemon::testing::human_turn_with_topic;

    let f = Fixture::new();
    let (runtime, context, intake) = setup(&f);
    let topics = crate::runtime::topic::TopicRegistry::new(f.runtime.shared_state());
    context.attach_topics(topics.clone());
    let features = integration_tests::features();
    let dir = f.dir.path().canonicalize().unwrap();

    let topic_a = topics
        .create_topic(
            "race-sess",
            "Background Audit".into(),
            None,
            None,
            miumiu_contracts::topic::TopicRouteSource::ColdStart,
        )
        .unwrap();

    let h = human_turn_with_topic(
        &context,
        "race-sess",
        Some(topic_a.topic_id),
        &format!("Run the background audit in `{}`", dir.display()),
        &features,
        FeatureScopeId::GLOBAL,
    )
    .await;
    let work_id = success(
        &intake
            .submit(
                h.turn.user_turn().unwrap(),
                IntakeProposal {
                    items: vec![creation(&f, "audit")],
                },
            )
            .await
            .unwrap()[0],
    )
    .work_id;
    drop(h);

    let round = f.start(work_id);
    f.propose(
        &round,
        f.report(
            &round,
            ReportNext::NeedDecision {
                child: None,
                question: "Approve schema lock?".into(),
                choices: vec!["yes".into(), "no".into()],
            },
            vec![],
        ),
    )
    .unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    assert_eq!(f.view(work_id).phase, WorkPhase::NeedsAnswer);

    // 1. Simulate the race where WorkDriver starts notifying while `busy` is true,
    // and the foreground turn simultaneously flips `busy` -> false and calls
    // `flush_pending_notices_if_idle`. Even if `notify_task` buffers using a stale
    // `busy = true` snapshot captured inside `notice_gate`, `flush_task` runs strictly
    // after `notify_task` releases `notice_gate` and drains the buffered notice.
    let busy_for_notify = true;
    let busy_for_flush = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let entered_check = Arc::new(tokio::sync::Notify::new());
    let release_check = Arc::new(tokio::sync::Notify::new());

    let intake_bg = intake.clone();
    let entered_bg = entered_check.clone();
    let release_bg = release_check.clone();
    let notify_task = tokio::spawn(async move {
        intake_bg
            .notify_work_state_with(work_id, move |_| async move {
                entered_bg.notify_one();
                release_bg.notified().await;
                busy_for_notify
            })
            .await
            .unwrap()
    });

    entered_check.notified().await;

    let intake_fg = intake.clone();
    let busy_fg = busy_for_flush.clone();
    let flush_task = tokio::spawn(async move {
        busy_fg.store(false, std::sync::atomic::Ordering::SeqCst);
        intake_fg
            .flush_pending_notices_if_idle("race-sess", || {
                busy_fg.load(std::sync::atomic::Ordering::SeqCst)
            })
            .await
            .unwrap()
    });
    tokio::task::yield_now().await;

    release_check.notify_one();
    let delivered_direct = notify_task.await.unwrap();
    let flushed_count = flush_task.await.unwrap();
    assert!(!delivered_direct, "notify observed busy=true and buffered");
    assert_eq!(
        flushed_count, 1,
        "serialized idle flush must drain the buffered notice immediately after notice_gate releases"
    );

    let _ = runtime;
    let turns = context.conversation("race-sess").await.unwrap();
    assert!(
        turns
            .iter()
            .any(|t| t.topic_id == Some(topic_a.topic_id) && t.run_id.starts_with("work-return-")),
        "foreground session must contain the delivered work return notice with none left stranded"
    );
}

/// A chat turn's model request opens with the session's prefixes: the board of
/// the session's other topics, each linked Work tagged with the version this
/// session was shown, then the ephemeral prompt contributions, then the
/// recalled memories, all ahead of the user's words and none kept in history.
/// A Work round's request carries none of them.
#[tokio::test]
async fn chat_prefixes_reach_the_chat_request_but_not_history_or_a_work_round() {
    use crate::daemon::testing::human_turn_with_topic;
    use crate::llm::{providers::mock::{MockModel, MockStreamEvent}, types::ChatContentPart};
    use miumiu_contracts::topic::TopicRouteSource;
    use mmdb::context::{MemoryBody, MemoryClass, MemoryInput, MemoryOrigin};
    const EPHEMERAL: &str = "ephemeral contribution q3v";
    const PERSONAL: &str = "the owner keeps bees z8w";
    const ASKED: &str = "what should I pick up next k2m";
    const BOARD: &str = "[Active Topics Board";

    let f = Fixture::new();
    let (work, context, intake) = setup(&f);
    let topics = crate::runtime::topic::TopicRegistry::new(f.runtime.shared_state());
    context.attach_topics(topics.clone());
    let focus = topics.create_topic("front", "Research A".into(), None, None, TopicRouteSource::ColdStart).unwrap();
    let other = topics.create_topic("front", "Research B".into(), None, None, TopicRouteSource::ModelRouter).unwrap();
    let dir = f.dir.path().canonicalize().unwrap();
    let shown = human_turn_with_topic(&context, "front", Some(other.topic_id), &format!("Research topic B in `{}`", dir.display()), &integration_tests::features(), FeatureScopeId::GLOBAL).await;
    let linked = success(&intake.submit(shown.turn.user_turn().unwrap(), IntakeProposal { items: vec![creation(&f, "beta-in-b")] }).await.unwrap()[0]).work_id;
    shown.end().await;
    let body = MemoryBody { class: MemoryClass::Personal, text: PERSONAL.into(), origin: MemoryOrigin::Owner };
    context.database.context(context.access(None, mmdb::Actor::User)).unwrap()
        .save_memory(mmdb::OperationId::new(), MemoryInput { body, sources: Vec::new() }).unwrap();

    let answer = |text: &str| vec![MockStreamEvent::text(text), MockStreamEvent::final_response_with_total_tokens(10)];
    let model = MockModel::from_stream_turns([answer("noted"), answer("research result for review")]);
    let tools = Arc::new(ToolRegistry::new());
    let sessions = super::execution_tests::sessions(&f, &work, context.clone(), tools.clone(), super::execution_tests::ledger(&f), model.clone()).await;
    sessions.prompts().add("test/ephemeral", 0, crate::agent::prompt::PromptTarget::Ephemeral, None, |_| EPHEMERAL.into()).unwrap();
    sessions.attach_work_intake(intake.clone());

    let chat = sessions.try_create_session("front").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = chat.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_topic_id(Some(focus.topic_id), None);
    chat.run_test_prepared(prepared, parts).await.unwrap();
    let sent = serde_json::to_string(&model.requests()[0]).unwrap();
    let at = |needle: &str| sent.find(needle).unwrap_or_else(|| panic!("{needle:?} is missing from {sent}"));
    assert!(sent[at(BOARD)..].contains(&format!("title=\\\"Research B\\\" status=active works=[{linked}(cycle=")), "{sent}");
    assert!(!sent[at(BOARD)..at(EPHEMERAL)].contains("Research A"), "the focus topic is not on its own board");
    assert!(at(BOARD) < at(EPHEMERAL) && at(EPHEMERAL) < at(PERSONAL) && at(PERSONAL) < at(ASKED), "{sent}");
    let kept = serde_json::to_string(&context.restore_window("front").await.unwrap()).unwrap();
    assert!(kept.contains(ASKED) && [BOARD, EPHEMERAL, PERSONAL].iter().all(|p| !kept.contains(p)), "{kept}");

    let id = super::execution_tests::create(&f, WorkBudget::default());
    let input = super::execution_tests::reserve(&f, id);
    let _ = sessions.run_work(super::execution_tests::claim(&f, &tools, input, vec![])).await;
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let round = serde_json::to_string(&requests[1]).unwrap();
    assert!(round.contains("Continue the authorized work"), "{round}");
    assert!([BOARD, EPHEMERAL, PERSONAL].iter().all(|p| !round.contains(p)), "{round}");
}

/// A Work created from a chat turn runs no wider than the attempt that
/// created it: a plan turn's Work plans and an approval-required turn's
/// asks, both frozen into the spec; a full-access turn's Work keeps its
/// unattended default. A Work's own shell then runs unasked (O1), so only an
/// attempt that runs commands unasked may grant it: one that asks before
/// them, at auto-accept-edits or approval-required, creates no such Work.
#[tokio::test]
async fn a_work_created_in_chat_runs_no_wider_than_the_turn_that_created_it() {
    use crate::harness::HarnessSelection;
    use crate::llm::{providers::mock::{MockModel, MockStreamEvent}, types::ChatContentPart};
    use miumiu_contracts::permission::{EffectiveMode, InteractionMode, RuntimeMode};
    let f = Fixture::new();
    let (work, context, intake) = setup(&f);
    let dir = f.dir.path().canonicalize().unwrap();
    // The tool's strict schema names every field, null where left out.
    let proposal = |goal: &str| serde_json::json!({"items": [{
        "basis": format!("The human explicitly assigned {goal}"), "work_id": null, "expected_revision": null,
        "action": {"kind": "create", "related_work": null, "related_artifacts": null, "spec": {
            "goal": goal, "requirements": ["Written comparison with sources"], "directories": [dir],
            "coding": null, "constraints": null, "web_origins": null, "completion": null, "budget": null,
        }},
    }]});
    let turn = |goal: &str| vec![
        vec![MockStreamEvent::tool_call(goal, "work_intake", proposal(goal)), MockStreamEvent::final_response_with_total_tokens(10)],
        vec![MockStreamEvent::text("created"), MockStreamEvent::final_response_with_total_tokens(10)],
    ];
    let model = MockModel::from_stream_turns(["planned", "asking", "free"].into_iter().flat_map(turn));
    // The front tools, registered as the composition root registers them.
    let registry = Arc::new(ToolRegistry::new());
    let _front: Vec<_> = front_tools::tools(intake.clone()).into_iter().map(|t| registry.register_scoped(FeatureScopeId::GLOBAL, t).unwrap()).collect();
    let sessions = super::execution_tests::sessions(&f, &work, context.clone(), registry, super::execution_tests::ledger(&f), model).await;
    sessions.attach_work_intake(intake.clone());
    let chat = sessions.try_create_session("front").await.unwrap();
    let mut created = Vec::new();
    for (goal, selection) in [
        ("planned", HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() }),
        ("asking", HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() }),
        ("free", HarnessSelection::default()),
    ] {
        let text = format!("Please create the {goal} work");
        let parts = vec![ChatContentPart::text(&text)];
        let mut prepared = chat.prepare_turn_with_attachments(&text, parts.clone(), Vec::new());
        prepared.bind_harness(selection);
        let receipt = crate::runtime::chat_requests::ChatRequestReceipt {
            schema_version: 1,
            session_id: "front".into(),
            message_id: uuid::Uuid::new_v4().to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
            run: prepared.run_context().clone(),
            content_digest: crate::runtime::chat_requests::content_digest(&parts, &parts).unwrap(),
        };
        prepared.bind_human_input(crate::runtime::chat_requests::accept(crate::daemon::HumanMessageOrigin::for_test(), context.state.clone(), receipt).unwrap());
        chat.run_test_prepared(prepared, parts).await.unwrap();
        let WorkQueryResult::List(page) = f.work.query(WorkQuery::List { phase: None, after: None, limit: 50 }).unwrap() else { unreachable!() };
        let id = page.items.iter().map(|w| w.work_id).find(|id| !created.contains(id)).unwrap_or_else(|| panic!("the {goal} turn created no Work"));
        created.push(id);
    }
    let harness: Vec<_> = created.iter().map(|id| f.view(*id).spec.definition.harness).collect();
    assert_eq!(harness, [
        HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() },
        HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() },
        HarnessSelection::default(),
    ]);

    // A coding Work holding its shell, from attempts at each runtime mode: the
    // ones that ask before commands are refused for the shell; a full-access
    // one passes that rule and fails only later, on the research features
    // this turn holds, which grant no shell.
    const REFUSED: &str = "change shell authorization or personal plans through the authorized Work form or CLI";
    for runtime in RuntimeMode::ALL {
        let h = human(&context, &format!("Fix the bug in `{}` and run its tests", dir.display())).await;
        let mut item = creation(&f, "shell");
        let IntakeAction::Create { spec, .. } = &mut item.action else { unreachable!() };
        spec.directories.clear();
        spec.coding = Some(CodingProject { repository: dir.clone(), base: "HEAD".into(), shell: true });
        let attempt = EffectiveMode { runtime, interaction: InteractionMode::Default, requested: Some(runtime), fallback: false };
        let error = intake.submit_from(h.turn.user_turn().unwrap(), IntakeProposal { items: vec![item] }, Some(attempt)).await.unwrap_err().to_string();
        assert_eq!(error.contains(REFUSED), runtime != RuntimeMode::FullAccess, "{runtime:?}: {error}");
    }
    assert_eq!(total(&f), created.len());
}
