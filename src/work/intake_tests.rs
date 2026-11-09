use super::*;
use crate::{
    daemon::testing::human_turn,
    features::FeatureScopeId,
    runtime::context::ContextCoordinator,
    tools::{registry::ToolRegistry, types::*},
    work::{front_tools, intake::*, *},
};
use serde_json::json;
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
    IntakeItem {
        source_clarification: None,
        basis: format!("The human explicitly assigned {goal}"),
        action: IntakeAction::Create {
            spec,
            related_work: None,
            related_artifacts: vec![],
        },
        work_id: None,
        expected_revision: None,
    }
}
fn item(f: &Fixture, work: WorkId, action: IntakeAction) -> IntakeItem {
    IntakeItem {
        source_clarification: None,
        basis: "Current human instruction".into(),
        work_id: Some(work),
        expected_revision: Some(f.view(work).revision),
        action,
    }
}
fn success(outcome: &IntakeOutcome) -> WorkReceipt {
    match outcome {
        IntakeOutcome::Succeeded { receipt, .. } => receipt.clone(),
        other => panic!("{other:?}"),
    }
}
fn total(f: &Fixture) -> usize {
    match f
        .engine
        .query(WorkQuery::List {
            phase: None,
            after: None,
            limit: 50,
        })
        .unwrap()
    {
        WorkQueryResult::List(p) => p.items.len(),
        _ => unreachable!(),
    }
}
fn features() -> FeatureSnapshot {
    super::integration_tests::features()
}
async fn human(
    context: &Arc<ContextCoordinator>,
    text: &str,
) -> crate::daemon::testing::TestHumanTurn {
    human_turn(context, "front", text, &features(), FeatureScopeId::GLOBAL).await
}

#[tokio::test]
async fn one_message_freezes_partial_receipts_and_preserves_canonical_authority() {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let existing = f.create(CompletionPolicy::HumanReview);
    let prior_human_count = context
        .history("front", 0, 100)
        .await
        .unwrap()
        .entries
        .iter()
        .filter(|e| {
            e.history
                .as_ref()
                .is_some_and(|h| h.kind == HistoryKind::UserMessage)
        })
        .count();
    let human = human(
        &context,
        &format!(
            "Create alpha and beta from directory `{}`, and pause the old task.",
            f.dir.path().canonicalize().unwrap().display()
        ),
    )
    .await;
    let handle = human.turn.user_turn().unwrap();
    let mut bad = item(&f, existing, IntakeAction::Pause);
    bad.expected_revision = Some(999);
    let proposal = IntakeProposal {
        items: vec![creation(&f, "alpha"), bad, creation(&f, "beta")],
    };
    let first = intake.submit(handle, proposal.clone()).await.unwrap();
    assert!(matches!(&first[1], IntakeOutcome::Failed { .. }));
    assert_eq!(total(&f), 3);
    let alpha = success(&first[0]);
    let beta = success(&first[2]);
    let replay = intake.submit(handle, proposal.clone()).await.unwrap();
    assert_eq!(alpha, success(&replay[0]));
    assert_eq!(beta, success(&replay[2]));
    let mut changed = proposal;
    changed.items[0].basis.push('!');
    assert!(intake
        .submit(handle, changed)
        .await
        .unwrap_err()
        .to_string()
        .contains("different proposal"));
    assert_eq!(total(&f), 3);
    let view = f.view(alpha.work_id);
    assert_eq!(view.spec.authorization_source, *handle.original());
    assert_eq!(f.inputs(alpha.work_id)[0].source, *handle.original());
    let header =
        f.db.context(ContextAccess::new("local-user", Actor::System))
            .unwrap()
            .inspect_header(&view.spec.definition.goal)
            .unwrap();
    assert_eq!(
        header.information,
        mmdb::context::InformationKind::Inference
    );
    assert!(header.history.is_none());
    assert_eq!(header.sources, vec![handle.original().clone()]);
    let history = context.history("front", 0, 100).await.unwrap();
    assert_eq!(
        history
            .entries
            .iter()
            .filter(|e| e
                .history
                .as_ref()
                .is_some_and(|h| h.kind == HistoryKind::UserMessage))
            .count(),
        prior_human_count + 1
    );
}

#[tokio::test]
async fn committed_items_repair_after_lost_result_without_submitting_remaining_items() {
    let f = Fixture::new();
    let (runtime, context, intake) = setup(&f);
    let human = human(
        &context,
        &format!(
            "Create alpha and beta using directory `{}`.",
            f.dir.path().canonicalize().unwrap().display()
        ),
    )
    .await;
    let handle = human.turn.user_turn().unwrap().clone();
    intake.fail_after_command.store(true, Ordering::SeqCst);
    let proposal = IntakeProposal {
        items: vec![creation(&f, "alpha"), creation(&f, "beta")],
    };
    assert!(intake.submit(&handle, proposal).await.is_err());
    assert_eq!(total(&f), 1);
    drop(human);
    drop(intake);
    let intake = WorkIntake::new(runtime, context.clone());
    intake.repair_session("front").await.unwrap();
    let receipts = intake.receipts("front", handle.message_id()).await.unwrap();
    assert!(matches!(receipts[0], IntakeOutcome::Succeeded { .. }));
    assert!(matches!(receipts[1], IntakeOutcome::NotSubmitted { .. }));
    assert_eq!(total(&f), 1);
    assert!(context.conversation("front").await.unwrap().iter().flat_map(|t|&t.items).any(|i|matches!(&i.content,crate::runtime::conversation::ConversationItemContent::Notice{text,..} if text.contains("已受理工作"))));
}

#[tokio::test]
async fn incremental_follow_up_preserves_contracts_and_resumes_in_one_revision() {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let h = human(
        &context,
        &format!(
            "Research alpha using directory `{}`, then wait for my acceptance.",
            f.dir.path().canonicalize().unwrap().display()
        ),
    )
    .await;
    let receipt = success(
        &intake
            .submit(
                h.turn.user_turn().unwrap(),
                IntakeProposal {
                    items: vec![creation(&f, "alpha")],
                },
            )
            .await
            .unwrap()[0],
    );
    let id = receipt.work_id;
    let h = human(&context, "Pause it.").await;
    intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![item(&f, id, IntakeAction::Pause)],
            },
        )
        .await
        .unwrap();
    let before = f.view(id);
    let amendment:SpecAmendment=serde_json::from_value(json!({"base_spec_revision":before.spec.revision,"constraints":[{"kind":"add","text":"Use only independently verifiable evidence"}]})).unwrap();
    let h = human(&context, "Add a requirement for verifiable evidence.").await;
    intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![item(
                    &f,
                    id,
                    IntakeAction::FollowUp {
                        amendment: Some(amendment),
                        purpose: InputPurpose::Instruction,
                        resume: false,
                        answer: None,
                    },
                )],
            },
        )
        .await
        .unwrap();
    let after = f.view(id);
    assert_eq!(after.phase, WorkPhase::Paused);
    assert_eq!(
        after.spec.definition.mandate,
        before.spec.definition.mandate
    );
    assert_eq!(
        after.spec.definition.requirements,
        before.spec.definition.requirements
    );
    assert_eq!(
        after.spec.definition.completion,
        before.spec.definition.completion
    );
    assert_eq!(after.spec.definition.constraints.len(), 1);
    let amendment=serde_json::from_value(json!({"base_spec_revision":after.spec.revision,"goal":"Compare alpha and beta","max_model_calls":{"kind":"clear"}})).unwrap();
    let h = human(
        &context,
        "Expand it to beta, remove the call limit, and continue.",
    )
    .await;
    let receipt = success(
        &intake
            .submit(
                h.turn.user_turn().unwrap(),
                IntakeProposal {
                    items: vec![item(
                        &f,
                        id,
                        IntakeAction::FollowUp {
                            amendment: Some(amendment),
                            purpose: InputPurpose::Instruction,
                            resume: true,
                            answer: None,
                        },
                    )],
                },
            )
            .await
            .unwrap()[0],
    );
    let updated = f.view(id);
    assert_eq!(receipt.revision, after.revision + 1);
    assert!(updated.pause.is_none());
    assert_eq!(updated.spec.definition.mandate.budget.max_model_calls, None);
    assert_eq!(
        updated.spec.definition.constraints,
        after.spec.definition.constraints
    );
}

struct Relay;
#[async_trait::async_trait]
impl ToolHandler for Relay {
    async fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::to_value(
            ctx.tool_snapshot()
                .unwrap()
                .execute("work_intake", input, ctx)
                .await?,
        )?)
    }
}
#[tokio::test]
async fn frontend_dispatch_denies_internal_nested_expired_and_cancelled_turns() {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let features = features();
    let registry = ToolRegistry::new();
    let mut registrations = front_tools::tools(intake)
        .into_iter()
        .map(|t| registry.register_scoped(FeatureScopeId::GLOBAL, t).unwrap())
        .collect::<Vec<_>>();
    let mut relay = registry
        .snapshot_for_user(FeatureScopeId::GLOBAL, &features, None)
        .list_tools();
    assert!(relay.is_empty());
    let mut tool = front_tools::tools(WorkIntake::new(
        super::integration_tests::runtime(&f),
        context.clone(),
    ))
    .remove(0);
    tool.name = "relay".into();
    tool.handler = Arc::new(Relay);
    registrations.push(
        registry
            .register_scoped(FeatureScopeId::GLOBAL, tool)
            .unwrap(),
    );
    relay = registry
        .snapshot(FeatureScopeId::GLOBAL, &features)
        .list_tools();
    assert_eq!(relay.len(), 1);
    let h = human(
        &context,
        &format!(
            "Create alpha using directory `{}`.",
            f.dir.path().canonicalize().unwrap().display()
        ),
    )
    .await;
    let handle = h.turn.user_turn().unwrap().clone();
    let snapshot = registry.snapshot_for_user(FeatureScopeId::GLOBAL, &features, Some(&handle));
    let mut ctx = ToolInvocationContext::global(&features).with_run(handle.run().clone());
    ctx.user_turn = Some(handle.clone());
    let input = serde_json::to_value(IntakeProposal {
        items: vec![creation(&f, "alpha")],
    })
    .unwrap();
    let nested = snapshot.execute("relay", &input, &ctx).await.unwrap();
    assert!(nested.success);
    assert_eq!(nested.output["outcome"], "rejectedBeforeDispatch");
    assert_eq!(total(&f), 0);
    let bare = ToolInvocationContext::global(&features).with_run(handle.run().clone());
    assert!(
        !snapshot
            .execute("work_intake", &input, &bare)
            .await
            .unwrap()
            .success
    );
    h.aborted.store(true, Ordering::SeqCst);
    assert!(
        !snapshot
            .execute("work_intake", &input, &ctx)
            .await
            .unwrap()
            .success
    );
    h.aborted.store(false, Ordering::SeqCst);
    drop(h);
    assert!(
        !snapshot
            .execute("work_intake", &input, &ctx)
            .await
            .unwrap()
            .success
    );
    assert_eq!(total(&f), 0);
}

#[tokio::test]
async fn freshly_queried_delivery_cannot_upgrade_an_old_acceptance_and_completion_queries_do_not_execute(
) {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let id = f.create(CompletionPolicy::HumanReview);
    let first = f.reviewable(id);
    let h = human(&context, "Show the report.").await;
    intake
        .present_query(
            h.turn.user_turn().unwrap(),
            "show-old",
            &first,
            "Old report v1".into(),
            None,
        )
        .await
        .unwrap();
    drop(h);
    f.command(
        id,
        UserAction::AppendInput {
            source: f.user("new instruction").source,
            purpose: InputPurpose::Material,
        },
    )
    .unwrap();
    let second = f.reviewable(id);
    assert_ne!(first.current_delivery, second.current_delivery);
    let h = human(&context, "Accept it.").await;
    let handle = h.turn.user_turn().unwrap();
    let _basis = intake.basis(handle).unwrap();
    intake
        .present_query(handle, "show-new", &second, "New report v2".into(), None)
        .await
        .unwrap();
    let accept = |view: &WorkView| IntakeAction::Accept {
        cycle_no: view.cycle_no,
        spec_revision: view.spec.revision,
        delivery_version: view.current_delivery.unwrap(),
    };
    assert!(intake
        .submit(
            handle,
            IntakeProposal {
                items: vec![item(&f, id, accept(&second))]
            }
        )
        .await
        .is_err());
    let old = intake
        .submit(
            handle,
            IntakeProposal {
                items: vec![item(&f, id, accept(&first))],
            },
        )
        .await
        .unwrap();
    assert!(matches!(old[0], IntakeOutcome::Failed { .. }));
    assert_ne!(f.view(id).phase, WorkPhase::Completed);
    let h = human(&context, "Accept the newly shown v2.").await;
    let done = intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![item(&f, id, accept(&second))],
            },
        )
        .await
        .unwrap();
    success(&done[0]);
    assert_eq!(f.view(id).phase, WorkPhase::Completed);
    let before = f.view(id);
    let h = human(&context, "Explain the result.").await;
    intake
        .present_query(
            h.turn.user_turn().unwrap(),
            "completed-query",
            &before,
            "Completed result".into(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(f.view(id).revision, before.revision);
    assert!(f.view(id).active_run.is_none());
    let h = human(&context, "Continue revising this same goal.").await;
    success(
        &intake
            .submit(
                h.turn.user_turn().unwrap(),
                IntakeProposal {
                    items: vec![item(
                        &f,
                        id,
                        IntakeAction::FollowUp {
                            amendment: None,
                            purpose: InputPurpose::Instruction,
                            resume: true,
                            answer: None,
                        },
                    )],
                },
            )
            .await
            .unwrap()[0],
    );
    assert_eq!(f.view(id).cycle_no, before.cycle_no + 1);
}

#[tokio::test]
async fn clear_and_undo_invalidate_dialogue_without_deleting_work_or_replaying_old_input() {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let h = human(
        &context,
        &format!(
            "Create alpha from directory `{}`.",
            f.dir.path().canonicalize().unwrap().display()
        ),
    )
    .await;
    let handle = h.turn.user_turn().unwrap().clone();
    let proposal = IntakeProposal {
        items: vec![creation(&f, "alpha")],
    };
    let first = intake.submit(&handle, proposal.clone()).await.unwrap();
    let id = success(&first[0]).work_id;
    context.clear_session_view("front").await.unwrap();
    assert!(intake.submit(&handle, proposal).await.is_err());
    intake.repair_session("front").await.unwrap();
    assert!(context.conversation("front").await.unwrap().is_empty());
    let h = human(&context, "Pause it.").await;
    let basis = intake.basis(h.turn.user_turn().unwrap()).unwrap();
    assert!(basis.associated.is_empty());
    assert!(basis.presented.is_empty());
    let before = f.view(id);
    intake
        .present_query(
            h.turn.user_turn().unwrap(),
            "show-after-clear",
            &before,
            "Work details".into(),
            None,
        )
        .await
        .unwrap();
    context
        .set_disposition(
            "front",
            &h.turn.run.run_id,
            crate::runtime::conversation::ConversationDisposition::Undone,
        )
        .await
        .unwrap();
    assert!(h
        .turn
        .user_turn()
        .unwrap()
        .validate(FeatureScopeId::GLOBAL, Some(&h.turn.run))
        .await
        .is_err());
    let h = human(&context, "Accept it.").await;
    assert!(intake
        .basis(h.turn.user_turn().unwrap())
        .unwrap()
        .presented
        .is_empty());
    assert_eq!(f.view(id).revision, before.revision);
    assert_eq!(total(&f), 1);
}

#[tokio::test]
async fn ambiguous_associations_and_withdrawn_originals_cannot_authorize_follow_up() {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let h = human(
        &context,
        &format!(
            "Create independent alpha and beta tasks using directory `{}`.",
            f.dir.path().canonicalize().unwrap().display()
        ),
    )
    .await;
    let outcomes = intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![creation(&f, "alpha"), creation(&f, "beta")],
            },
        )
        .await
        .unwrap();
    let alpha = success(&outcomes[0]).work_id;
    let beta = success(&outcomes[1]).work_id;
    let h = human(&context, "Pause it.").await;
    let handle = h.turn.user_turn().unwrap();
    assert_eq!(intake.basis(handle).unwrap().associated.len(), 2);
    let mut ambiguous = item(&f, alpha, IntakeAction::Pause);
    ambiguous.work_id = None;
    assert!(intake
        .submit(
            handle,
            IntakeProposal {
                items: vec![ambiguous]
            }
        )
        .await
        .is_err());
    let before = f.view(alpha).revision;
    f.retract(handle.original().clone());
    assert!(intake
        .submit(
            handle,
            IntakeProposal {
                items: vec![item(&f, alpha, IntakeAction::Pause)]
            }
        )
        .await
        .is_err());
    assert_eq!(f.view(alpha).revision, before);
    assert_eq!(f.view(beta).phase, WorkPhase::Queued);
}

#[tokio::test]
async fn a_versioned_answer_records_the_human_reply_without_unpausing_the_work() {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let id = f.create(CompletionPolicy::HumanReview);
    let round = f.start(id);
    let question = f.history(
        HistoryKind::AssistantMessage,
        Some(&round),
        vec![],
        "Which alternative, first or second?",
    );
    let report = f.report(
        &round,
        ReportNext::NeedDecision {
            child: None,
            question,
            choices: vec![],
        },
        vec![],
    );
    f.propose(&round, report).unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    f.command(id, UserAction::Pause).unwrap();
    let before = f.view(id);
    let version = match f
        .engine
        .query(WorkQuery::Attention {
            work_id: id,
            after: 0,
            limit: 10,
        })
        .unwrap()
    {
        WorkQueryResult::Attention(page) => {
            let q = page.items.last().unwrap();
            AttentionVersion {
                attention: q.id,
                revision: q.revision,
            }
        }
        _ => unreachable!(),
    };
    let h = human(&context, "Show the pending question.").await;
    intake
        .present_query(
            h.turn.user_turn().unwrap(),
            "question-before-reply",
            &before,
            "Which alternative, first or second?".into(),
            Some(version.clone()),
        )
        .await
        .unwrap();
    drop(h);
    let h = human(&context, "The second one.").await;
    let outcome = intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![item(
                    &f,
                    id,
                    IntakeAction::FollowUp {
                        amendment: None,
                        purpose: InputPurpose::Instruction,
                        resume: false,
                        answer: Some(version),
                    },
                )],
            },
        )
        .await
        .unwrap();
    success(&outcome[0]);
    let after = f.view(id);
    assert_eq!(after.phase, WorkPhase::Paused);
    assert!(after.active_run.is_none());
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(
        f.inputs(id).last().unwrap().source,
        *h.turn.user_turn().unwrap().original()
    );
}

#[tokio::test]
async fn new_sources_need_human_spelling_or_a_prior_presented_choice() {
    use crate::work::source_scope::SourceOption;
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let h = human(
        &context,
        "Research Rust cancellation and deliver a short report.",
    )
    .await;
    let mut create = creation(&f, "Rust cancellation");
    assert!(intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![create.clone()]
            }
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("new source scope"));
    if let IntakeAction::Create { spec, .. } = &mut create.action {
        spec.directories.clear();
        spec.web_origins = vec!["https://docs.rs".into()];
    }
    assert!(intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![create.clone()]
            }
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("new source scope"));
    assert_eq!(total(&f), 0);
    let options = intake
        .clarify_sources(
            h.turn.user_turn().unwrap(),
            "Which sources may this research use?".into(),
            vec![
                SourceOption {
                    label: "Local supplied directory".into(),
                    directories: vec![f.dir.path().canonicalize().unwrap()],
                    web_origins: vec![],
                },
                SourceOption {
                    label: "Rust API documentation".into(),
                    directories: vec![],
                    web_origins: vec!["https://docs.rs/tokio/latest/".into()],
                },
            ],
        )
        .await
        .unwrap();
    create.source_clarification = Some(options[1].id.clone());
    // Presenting a choice during this turn is never permission to select it.
    assert!(intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![create.clone()]
            }
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("new source scope"));
    assert_eq!(total(&f), 0);
    drop(h);
    let h = human(&context, "Use the second option and start that report.").await;
    let result = intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![create],
            },
        )
        .await
        .unwrap();
    let id = success(&result[0]).work_id;
    assert_eq!(total(&f), 1);
    let scope = f
        .view(id)
        .spec
        .definition
        .constraints
        .last()
        .unwrap()
        .clone();
    let header =
        f.db.context(ContextAccess::new("local-user", Actor::System))
            .unwrap()
            .inspect_header(&scope)
            .unwrap();
    assert!(header
        .sources
        .contains(h.turn.user_turn().unwrap().original()));
    assert!(header.sources.contains(&options[1].presentation));
    drop(h);
    let h = human(&context, "Add one more useful source and continue.").await;
    let patch=serde_json::from_value(json!({"base_spec_revision":f.view(id).spec.revision,"add_web_origins":["https://tokio.rs"]})).unwrap();
    let before = f.view(id).revision;
    assert!(intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![item(
                    &f,
                    id,
                    IntakeAction::FollowUp {
                        amendment: Some(patch),
                        purpose: InputPurpose::Instruction,
                        resume: true,
                        answer: None
                    }
                )]
            }
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("new source scope"));
    assert_eq!(f.view(id).revision, before);
    drop(h);
    context.clear_session_view("front").await.unwrap();
    let h = human(&context, "The second one.").await;
    assert!(intake
        .basis(h.turn.user_turn().unwrap())
        .unwrap()
        .source_options
        .is_empty());
    let mut create = creation(&f, "another report");
    create.source_clarification = Some(options[1].id.clone());
    if let IntakeAction::Create { spec, .. } = &mut create.action {
        spec.directories.clear();
        spec.web_origins = vec!["https://docs.rs".into()];
    }
    assert!(intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![create]
            }
        )
        .await
        .is_err());
    assert_eq!(total(&f), 1);
    f.retract(options[1].presentation.clone());
    assert!(f
        .internal(
            id,
            InternalAction::Assign {
                session_id: format!("worker-{id}"),
                environment_id: None
            }
        )
        .is_err());
}

#[tokio::test]
async fn human_url_origin_grants_do_not_match_different_hosts() {
    let f = Fixture::new();
    let (_runtime, context, intake) = setup(&f);
    let h = human(
        &context,
        "Research https://docs.rs/tokio/latest/ 。 Save a short report for my review.",
    )
    .await;
    let mut create = creation(&f, "Read supplied API documentation");
    if let IntakeAction::Create { spec, .. } = &mut create.action {
        spec.directories.clear();
        spec.web_origins = vec!["https://docs.rs.evil.example".into()];
    }
    assert!(intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![create.clone()]
            }
        )
        .await
        .is_err());
    if let IntakeAction::Create { spec, .. } = &mut create.action {
        spec.web_origins = vec!["https://docs.rs".into()];
    }
    assert!(matches!(
        intake
            .submit(
                h.turn.user_turn().unwrap(),
                IntakeProposal {
                    items: vec![create]
                }
            )
            .await
            .unwrap()[0],
        IntakeOutcome::Succeeded { .. }
    ));
    drop(h);
    let h = human(
        &context,
        &format!(
            "Use `{}/only-this-subdirectory` for another report.",
            f.dir.path().canonicalize().unwrap().display()
        ),
    )
    .await;
    assert!(intake
        .submit(
            h.turn.user_turn().unwrap(),
            IntakeProposal {
                items: vec![creation(&f, "Do not expand to the parent directory")]
            }
        )
        .await
        .is_err());
    assert_eq!(total(&f), 1);
}
