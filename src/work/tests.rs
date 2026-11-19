use super::{contracts::*, model::*, WorkEngine};
use crate::runtime::store::RuntimeStore;
use miumiu_core::{FeatureSnapshot, WorkBinding, WorkId};
use mmdb::context::{ContextAccess, HistoryInput, HistoryKind, RecordPin};
use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope};
use std::{
    collections::BTreeSet,
    sync::{Arc, Barrier},
};

struct Fixture {
    dir: tempfile::TempDir,
    engine: Arc<WorkEngine>,
    runtime: Arc<RuntimeStore>,
    db: Arc<MemoryDatabase>,
}

struct Round {
    binding: WorkBinding,
    id: String,
    inputs: Vec<u64>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(RuntimeStore::open(dir.path().join("state")).unwrap());
        let db = Arc::new(MemoryDatabase::create_context(dir.path().join("context")).unwrap());
        let engine = Arc::new(WorkEngine::new(runtime.clone(), db.clone(), "local-user").unwrap());
        Self {
            dir,
            engine,
            runtime,
            db,
        }
    }

    fn work_runtime(&self) -> Arc<crate::work::WorkRuntime> {
        let sandbox =
            crate::tools::sandbox::Sandbox::new(self.dir.path().to_owned(), Default::default())
                .unwrap();
        let runtime = crate::work::WorkRuntime::new(self.engine.clone(), sandbox);
        runtime.open_admission();
        runtime
    }

    fn reopen(self) -> Self {
        let Self {
            dir,
            engine,
            runtime,
            db,
        } = self;
        drop(engine);
        drop(runtime);
        drop(db);
        let runtime = Arc::new(RuntimeStore::open(dir.path().join("state")).unwrap());
        let db = Arc::new(MemoryDatabase::open_context(dir.path().join("context")).unwrap());
        let engine = Arc::new(WorkEngine::new(runtime.clone(), db.clone(), "local-user").unwrap());
        Self {
            dir,
            engine,
            runtime,
            db,
        }
    }

    fn history(
        &self,
        kind: HistoryKind,
        round: Option<&Round>,
        sources: Vec<RecordPin>,
        text: &str,
    ) -> RecordPin {
        let mut access = ContextAccess::new("local-user", Actor::System);
        let session = round.map_or_else(
            || "front".to_string(),
            |r| format!("worker-{}", r.binding.work_id),
        );
        access.session = Some(session.clone());
        access.run = round.map(|r| r.id.clone());
        self.db
            .context(access)
            .unwrap()
            .append_history(
                OperationId::new(),
                HistoryInput {
                    sources,
                    session,
                    event_id: uuid::Uuid::new_v4().to_string(),
                    scope: Scope::Personal,
                    kind,
                    media_type: "text/plain".into(),
                    occurred_at_ms: 1,
                    expected_sequence: None,
                },
                text.as_bytes(),
            )
            .unwrap()
            .pin
    }

    fn user(&self, text: &str) -> UserAuthority {
        UserAuthority::from_local_input(
            self.history(HistoryKind::UserMessage, None, vec![], text),
            FeatureSnapshot::default(),
        )
    }

    fn spec(&self, user: &UserAuthority, policy: CompletionPolicy) -> SpecDraft {
        SpecDraft {
            personal_goal: None,
            harness: Default::default(),
            goal: user.source.clone(),
            constraints: vec![],
            requirements: vec![DeliveryRequirement {
                key: "report".into(),
                description: user.source.clone(),
            }],
            completion: policy,
            mandate: Mandate {
                orchestration: Default::default(),
                resources: vec![WorkResource::WorkArtifacts],
                actions: BTreeSet::from([WorkAction::Read, WorkAction::SaveArtifact]),
                features: user.features.clone(),
                budget: WorkBudget {
                    max_model_calls: Some(20),
                    ..Default::default()
                },
            },
        }
    }

    fn create(&self, policy: CompletionPolicy) -> WorkId {
        let user = self.user("research this topic");
        self.engine
            .create(
                &user,
                CreateWork {
                    operation_id: OperationId::new(),
                    spec: self.spec(&user, policy),
                    related_work: None,
                },
            )
            .unwrap()
            .work_id
    }

    fn view(&self, id: WorkId) -> WorkView {
        match self.engine.query(WorkQuery::Get(id)).unwrap() {
            WorkQueryResult::Work(view) => view,
            _ => panic!("expected work"),
        }
    }

    fn command(&self, id: WorkId, action: UserAction) -> WorkResult<WorkReceipt> {
        let user = self.user("explicit local command");
        self.command_as(id, &user, action)
    }

    fn command_as(
        &self,
        id: WorkId,
        user: &UserAuthority,
        action: UserAction,
    ) -> WorkResult<WorkReceipt> {
        self.engine.command(
            user,
            WorkCommand {
                operation_id: OperationId::new(),
                work_id: id,
                expected_revision: self.view(id).revision,
                action,
            },
        )
    }

    fn internal(&self, id: WorkId, action: InternalAction) -> WorkResult<WorkReceipt> {
        self.engine.internal(InternalCommand {
            operation_id: OperationId::new(),
            work_id: id,
            expected_revision: self.view(id).revision,
            action,
        })
    }

    fn inputs(&self, id: WorkId) -> Vec<WorkInput> {
        match self
            .engine
            .query(WorkQuery::Inputs {
                work_id: id,
                after: 0,
                limit: 200,
            })
            .unwrap()
        {
            WorkQueryResult::Inputs(page) => page.items,
            _ => panic!("expected inputs"),
        }
    }

    fn start(&self, id: WorkId) -> Round {
        if self.view(id).assignment.is_none() {
            self.internal(
                id,
                InternalAction::Assign {
                    session_id: format!("worker-{id}"),
                    environment_id: None,
                },
            )
            .unwrap();
        }
        let round = Round {
            binding: self.view(id).assignment.unwrap(),
            id: uuid::Uuid::new_v4().to_string(),
            inputs: self
                .inputs(id)
                .into_iter()
                .filter(|i| i.status == InputStatus::Pending)
                .map(|i| i.sequence)
                .take(MAX_ROUND_INPUTS)
                .collect(),
        };
        self.internal(
            id,
            InternalAction::ReserveRound {
                binding: round.binding,
                run_id: round.id.clone(),
                inputs: round.inputs.clone(),
            },
        )
        .unwrap();
        let sources = self
            .inputs(id)
            .into_iter()
            .filter(|i| round.inputs.contains(&i.sequence))
            .map(|i| i.source)
            .collect();
        let history = self.history(
            HistoryKind::Notice,
            Some(&round),
            sources,
            "execution input manifest",
        );
        self.internal(
            id,
            InternalAction::DeliverInputs {
                binding: round.binding,
                run_id: round.id.clone(),
                history,
            },
        )
        .unwrap();
        round
    }

    fn report(&self, round: &Round, next: ReportNext, sources: Vec<RecordPin>) -> ReportDraft {
        let report = self.history(
            HistoryKind::AssistantMessage,
            Some(round),
            sources.clone(),
            "research report",
        );
        ReportDraft {
            report: report.clone(),
            processed_inputs: round.inputs.clone(),
            artifacts: vec![ArtifactEvidence {
                requirement: "report".into(),
                artifact: report,
                evidence: sources.clone(),
            }],
            new_sources: sources,
            next,
        }
    }

    fn propose(&self, round: &Round, proposal: ReportDraft) -> WorkResult<WorkReceipt> {
        self.internal(
            round.binding.work_id,
            InternalAction::Report {
                binding: round.binding,
                run_id: round.id.clone(),
                proposal,
            },
        )
    }

    fn finish(&self, round: &Round, outcome: RoundOutcome) -> WorkResult<WorkReceipt> {
        self.internal(
            round.binding.work_id,
            InternalAction::FinishRound {
                binding: round.binding,
                run_id: round.id.clone(),
                outcome,
            },
        )
    }

    fn reviewable(&self, id: WorkId) -> WorkView {
        let round = self.start(id);
        self.propose(&round, self.report(&round, ReportNext::Deliver, vec![]))
            .unwrap();
        assert_eq!(self.view(id).phase, WorkPhase::Running);
        self.finish(&round, RoundOutcome::Succeeded).unwrap();
        self.view(id)
    }

    fn accept_action(&self, view: &WorkView) -> UserAction {
        UserAction::Accept {
            cycle_no: view.cycle_no,
            spec_revision: view.spec.revision,
            delivery_version: view.current_delivery.unwrap(),
        }
    }

    fn retract(&self, pin: RecordPin) {
        self.db
            .context(ContextAccess::new("local-user", Actor::User))
            .unwrap()
            .retract(OperationId::new(), pin)
            .unwrap();
    }
}

#[test]
fn retries_return_original_receipts_even_after_other_commands_and_reject_content_reuse() {
    let f = Fixture::new();
    let user = f.user("create work");
    let request = CreateWork {
        operation_id: OperationId::new(),
        spec: f.spec(&user, CompletionPolicy::HumanReview),
        related_work: None,
    };
    let created = f.engine.create(&user, request.clone()).unwrap();
    f.command(created.work_id, UserAction::Pause).unwrap();
    assert_eq!(f.engine.create(&user, request.clone()).unwrap(), created);
    let mut different = request.clone();
    different.spec.completion = CompletionPolicy::OnDelivery;
    assert!(matches!(
        f.engine.create(&user, different),
        Err(WorkError::IdempotencyConflict)
    ));
    assert_eq!(f.inputs(created.work_id).len(), 1);
    assert_eq!(f.view(created.work_id).phase, WorkPhase::Paused);
    f.retract(user.source.clone());
    assert_eq!(f.engine.create(&user, request).unwrap(), created);
}

#[test]
fn concurrent_duplicate_creates_share_one_work_and_one_receipt() {
    let f = Fixture::new();
    let user = f.user("one assignment");
    let request = CreateWork {
        operation_id: OperationId::new(),
        spec: f.spec(&user, CompletionPolicy::HumanReview),
        related_work: None,
    };
    let barrier = Arc::new(Barrier::new(3));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let (engine, user, request, barrier) = (
            f.engine.clone(),
            user.clone(),
            request.clone(),
            barrier.clone(),
        );
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            engine.create(&user, request).unwrap()
        }));
    }
    barrier.wait();
    let first = threads.remove(0).join().unwrap();
    assert_eq!(threads.remove(0).join().unwrap(), first);
    match f
        .engine
        .query(WorkQuery::List {
            phase: None,
            after: None,
            limit: 50,
        })
        .unwrap()
    {
        WorkQueryResult::List(page) => assert_eq!(page.items.len(), 1),
        _ => panic!("expected list"),
    }
    assert_eq!(f.inputs(first.work_id).len(), 1);
}

#[test]
fn concurrent_user_commands_have_one_winner_without_partial_input_or_event_writes() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let expected = f.view(id).revision;
    let barrier = Arc::new(Barrier::new(3));
    let mut threads = Vec::new();
    for pause in [true, false] {
        let (engine, barrier, user) = (f.engine.clone(), barrier.clone(), f.user("command"));
        threads.push(std::thread::spawn(move || {
            let action = if pause {
                UserAction::Pause
            } else {
                UserAction::AppendInput {
                    source: user.source.clone(),
                    purpose: InputPurpose::Instruction,
                }
            };
            barrier.wait();
            (
                pause,
                engine.command(
                    &user,
                    WorkCommand {
                        operation_id: OperationId::new(),
                        work_id: id,
                        expected_revision: expected,
                        action,
                    },
                ),
            )
        }));
    }
    barrier.wait();
    let results = threads
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|(_, r)| r.is_ok()).count(), 1);
    assert!(results
        .iter()
        .any(|(_, r)| matches!(r, Err(WorkError::RevisionConflict { .. }))));
    let pause_won = results.iter().any(|(pause, r)| *pause && r.is_ok());
    assert_eq!(f.inputs(id).len(), if pause_won { 1 } else { 2 });
    assert_eq!(f.view(id).revision, expected + 1);
    match f
        .engine
        .query(WorkQuery::Events {
            work_id: id,
            after: 0,
            limit: 50,
        })
        .unwrap()
    {
        WorkQueryResult::Events(page) => assert_eq!(page.items.len(), 2),
        _ => panic!("expected events"),
    }
}

#[test]
fn paused_work_receives_input_and_settles_inflight_results_without_completing() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::OnDelivery);
    let round = f.start(id);
    let report = f.report(&round, ReportNext::Deliver, vec![]);
    f.command(id, UserAction::Pause).unwrap();
    let user = f.user("add this constraint");
    f.command_as(
        id,
        &user,
        UserAction::AppendInput {
            source: user.source.clone(),
            purpose: InputPurpose::Instruction,
        },
    )
    .unwrap();
    assert!(f.view(id).stop_requested);
    f.propose(&round, report).unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let paused = f.view(id);
    assert_eq!(paused.phase, WorkPhase::Paused);
    assert!(paused.active_run.is_none());
    assert_eq!(paused.pending_inputs, 2);
    assert!(paused.current_delivery.is_none());
    assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
    f.command(id, UserAction::Resume).unwrap();
    assert_eq!(f.engine.ready(None, 50).unwrap().items.len(), 1);
}

#[test]
fn cancellation_keeps_late_execution_evidence_and_cannot_be_reopened_or_resumed() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::OnDelivery);
    let round = f.start(id);
    let report = f.report(&round, ReportNext::Deliver, vec![]);
    f.command(id, UserAction::Cancel).unwrap();
    f.propose(&round, report).unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::EndedWithoutDelivery);
    assert!(f.view(id).active_run.is_none());
    assert!(matches!(
        f.command(id, UserAction::Resume),
        Err(WorkError::Blocked(_))
    ));
    assert!(matches!(
        f.command(id, UserAction::Reopen { spec: None }),
        Err(WorkError::Blocked(_))
    ));
    assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
}

#[test]
fn report_submission_is_not_delivery_and_human_acceptance_binds_the_visible_version() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let round = f.start(id);
    f.propose(&round, f.report(&round, ReportNext::Deliver, vec![]))
        .unwrap();
    let submitted = f.view(id);
    assert_eq!(submitted.phase, WorkPhase::Running);
    assert!(submitted.execution_sealed);
    assert_eq!(submitted.pending_inputs, 1);
    assert!(submitted.current_delivery.is_none());
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let review = f.view(id);
    assert_eq!(review.phase, WorkPhase::Reviewable);
    assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
    let user = f.user("accept this result");
    let request = WorkCommand {
        operation_id: OperationId::new(),
        work_id: id,
        expected_revision: review.revision,
        action: f.accept_action(&review),
    };
    let receipt = f.engine.command(&user, request.clone()).unwrap();
    assert_eq!(f.engine.command(&user, request).unwrap(), receipt);
    assert_eq!(f.view(id).phase, WorkPhase::Completed);
    match f
        .engine
        .query(WorkQuery::Cycles {
            work_id: id,
            after: 0,
            limit: 50,
        })
        .unwrap()
    {
        WorkQueryResult::Cycles(page) => assert_eq!(
            page.items[0].acceptance.as_ref().unwrap().source,
            user.source
        ),
        _ => panic!("expected cycles"),
    }
}

#[test]
fn agreed_delivery_completion_has_no_fabricated_acceptance_and_reopen_preserves_history() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::OnDelivery);
    let completed = f.reviewable(id);
    assert_eq!(completed.phase, WorkPhase::Completed);
    let old_delivery = completed.current_delivery.unwrap();
    f.command(id, UserAction::Reopen { spec: None }).unwrap();
    let reopened = f.view(id);
    assert_eq!(reopened.cycle_no, 2);
    assert_eq!(reopened.phase, WorkPhase::Queued);
    assert_eq!(
        reopened.spec.definition.mandate.budget.max_model_calls,
        Some(20)
    );
    assert!(reopened.current_delivery.is_none());
    assert!(matches!(
        f.command(
            id,
            UserAction::Accept {
                cycle_no: 1,
                spec_revision: 1,
                delivery_version: old_delivery
            }
        ),
        Err(WorkError::Invalid(_))
    ));
    match f
        .engine
        .query(WorkQuery::Cycles {
            work_id: id,
            after: 0,
            limit: 50,
        })
        .unwrap()
    {
        WorkQueryResult::Cycles(page) => {
            assert_eq!(page.items.len(), 2);
            assert!(matches!(
                page.items[0].outcome,
                Some(CycleOutcome::Completed { .. })
            ));
            assert!(page.items.iter().all(|cycle| cycle.acceptance.is_none()));
            assert!(page.items[1].outcome.is_none());
        }
        _ => panic!("expected cycles"),
    }
}

#[test]
fn input_arriving_after_report_prevents_obsolete_delivery_from_completing() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::OnDelivery);
    let round = f.start(id);
    f.propose(&round, f.report(&round, ReportNext::Deliver, vec![]))
        .unwrap();
    let user = f.user("also cover the alternative");
    f.command_as(
        id,
        &user,
        UserAction::AppendInput {
            source: user.source.clone(),
            purpose: InputPurpose::Instruction,
        },
    )
    .unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let view = f.view(id);
    assert_eq!(view.phase, WorkPhase::Queued);
    assert_eq!(view.pending_inputs, 1);
    assert!(view.current_delivery.is_none());
    assert!(matches!(
        f.inputs(id)[0].status,
        InputStatus::Processed { .. }
    ));
}

#[test]
fn changed_spec_invalidates_old_report_without_discarding_new_constraints() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::OnDelivery);
    let round = f.start(id);
    let old_report = f.report(&round, ReportNext::Deliver, vec![]);
    let user = f.user("revise the research scope");
    let spec = f.spec(&user, CompletionPolicy::HumanReview);
    f.command_as(
        id,
        &user,
        UserAction::Revise {
            spec: Box::new(spec.clone()),
        },
    )
    .unwrap();
    f.propose(&round, old_report).unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let view = f.view(id);
    assert_eq!(view.spec.definition, spec);
    assert_eq!(view.spec.revision, 2);
    assert_eq!(view.pending_inputs, 2);
    assert_eq!(view.phase, WorkPhase::Queued);
    assert!(view.current_delivery.is_none());
}

#[test]
fn acceptance_and_new_input_race_has_one_semantic_winner() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let view = f.reviewable(id);
    let barrier = Arc::new(Barrier::new(3));
    let mut threads = vec![];
    for accept in [true, false] {
        let (engine, barrier, user) =
            (f.engine.clone(), barrier.clone(), f.user("review response"));
        let action = if accept {
            f.accept_action(&view)
        } else {
            UserAction::AppendInput {
                source: user.source.clone(),
                purpose: InputPurpose::Instruction,
            }
        };
        let request = WorkCommand {
            operation_id: OperationId::new(),
            work_id: id,
            expected_revision: view.revision,
            action,
        };
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            (accept, engine.command(&user, request))
        }));
    }
    barrier.wait();
    let results = threads
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|(_, r)| r.is_ok()).count(), 1);
    assert!(results
        .iter()
        .any(|(_, r)| matches!(r, Err(WorkError::RevisionConflict { .. }))));
    let accepted = results.iter().any(|(accept, r)| *accept && r.is_ok());
    assert_eq!(
        f.view(id).phase,
        if accepted {
            WorkPhase::Completed
        } else {
            WorkPhase::Queued
        }
    );
    assert_eq!(f.view(id).pending_inputs, if accepted { 0 } else { 1 });
}

#[test]
fn retracted_source_blocks_acceptance_but_later_retraction_does_not_rewrite_completed_history() {
    let f = Fixture::new();
    let rejected_id = f.create(CompletionPolicy::HumanReview);
    let review = f.reviewable(rejected_id);
    f.retract(review.spec.definition.goal.clone());
    assert!(matches!(
        f.command(rejected_id, f.accept_action(&review)),
        Err(WorkError::SourceUnavailable(_))
    ));
    assert_eq!(f.view(rejected_id).revision, review.revision);
    assert_eq!(f.view(rejected_id).phase, WorkPhase::NeedsRecovery);

    let accepted_id = f.create(CompletionPolicy::HumanReview);
    let review = f.reviewable(accepted_id);
    f.command(accepted_id, f.accept_action(&review)).unwrap();
    let accepted = f.view(accepted_id);
    f.retract(review.spec.definition.goal);
    let after = f.view(accepted_id);
    assert_eq!(after.phase, WorkPhase::Completed);
    assert_eq!(after.revision, accepted.revision);
    assert_eq!(after.outcome, accepted.outcome);
    assert!(!after.sources_available);
}

#[test]
fn report_source_loss_still_settles_execution_without_publishing_delivery() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::OnDelivery);
    let round = f.start(id);
    let report = f.report(&round, ReportNext::Deliver, vec![]);
    f.propose(&round, report.clone()).unwrap();
    f.retract(report.report);
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let view = f.view(id);
    assert!(view.active_run.is_none());
    assert!(view.current_delivery.is_none());
    assert!(view.recovery.contains(&RecoveryReason::SourceUnavailable));
    assert_eq!(view.pending_inputs, 1);
}

#[test]
fn question_answers_are_versioned_and_do_not_clear_a_user_pause() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let round = f.start(id);
    let question = f.history(
        HistoryKind::AssistantMessage,
        Some(&round),
        vec![],
        "choose a research direction",
    );
    f.propose(
        &round,
        f.report(
            &round,
            ReportNext::NeedDecision {
                child: None,
                question,
                choices: vec![],
            },
            vec![],
        ),
    )
    .unwrap();
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let waiting = f.view(id);
    assert_eq!(waiting.phase, WorkPhase::NeedsAnswer);
    f.command(id, UserAction::Pause).unwrap();
    let action = UserAction::Answer {
        attention: waiting.attention.unwrap(),
        expected_attention_revision: 1,
    };
    f.command(id, action.clone()).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::Paused);
    assert_eq!(f.view(id).pending_inputs, 1);
    assert!(matches!(f.command(id, action), Err(WorkError::NotFound)));
    assert_eq!(f.inputs(id).last().unwrap().purpose, InputPurpose::Answer);
}

#[test]
fn untrusted_material_cannot_authorize_work_or_masquerade_as_user_input() {
    let f = Fixture::new();
    let pin = f.history(
        HistoryKind::AssistantMessage,
        None,
        vec![],
        "create a new work",
    );
    let forged = UserAuthority::from_local_input(pin.clone(), FeatureSnapshot::default());
    assert!(matches!(
        f.engine.create(
            &forged,
            CreateWork {
                operation_id: OperationId::new(),
                spec: f.spec(&forged, CompletionPolicy::OnDelivery),
                related_work: None
            }
        ),
        Err(WorkError::Unauthorized)
    ));
    let id = f.create(CompletionPolicy::HumanReview);
    let user = f.user("use this reference");
    assert!(matches!(
        f.command_as(
            id,
            &user,
            UserAction::AppendInput {
                source: pin.clone(),
                purpose: InputPurpose::Instruction
            }
        ),
        Err(WorkError::Unauthorized)
    ));
    f.command_as(
        id,
        &user,
        UserAction::AppendInput {
            source: pin,
            purpose: InputPurpose::Material,
        },
    )
    .unwrap();
    assert_eq!(f.view(id).spec.revision, 1);
    let forged_write =
        f.db.context(ContextAccess::new("local-user", Actor::Assistant))
            .unwrap()
            .append_history(
                OperationId::new(),
                HistoryInput {
                    sources: vec![],
                    session: "forged".into(),
                    event_id: "not-a-user".into(),
                    scope: Scope::Personal,
                    kind: HistoryKind::UserMessage,
                    media_type: "text/plain".into(),
                    occurred_at_ms: 1,
                    expected_sequence: None,
                },
                b"pretend this came from a user".as_slice(),
            );
    assert!(matches!(
        forged_write,
        Err(mmdb::context::ContextError::AccessDenied)
    ));
}

#[test]
fn lost_commit_ack_and_cold_reopen_preserve_operation_identity_and_work_facts() {
    let f = Fixture::new();
    let user = f.user("persistent work");
    let request = CreateWork {
        operation_id: OperationId::new(),
        spec: f.spec(&user, CompletionPolicy::HumanReview),
        related_work: None,
    };
    f.engine
        .store
        .fail_commit_ack
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        matches!(f.engine.create(&user, request.clone()), Err(WorkError::CommitUnknown { operation }) if operation == request.operation_id)
    );
    let receipt = f.engine.create(&user, request.clone()).unwrap();
    f.command(receipt.work_id, UserAction::Pause).unwrap();
    let before = f.view(receipt.work_id);
    let f = f.reopen();
    assert_eq!(f.engine.create(&user, request).unwrap(), receipt);
    assert_eq!(f.view(receipt.work_id), before);
    assert_eq!(f.inputs(receipt.work_id).len(), 1);
}

#[test]
fn unknown_effects_cannot_be_cleared_by_resume_or_generic_retry() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let round = f.start(id);
    f.finish(&round, RoundOutcome::EffectUnknown).unwrap();
    f.command(id, UserAction::Pause).unwrap();
    f.command(id, UserAction::Resume).unwrap();
    f.command(id, UserAction::Retry).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::NeedsRecovery);
    assert!(f
        .view(id)
        .recovery
        .contains(&RecoveryReason::UnknownEffects));
    assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
}

#[test]
fn bounded_pagination_and_repeated_ready_transitions_keep_indices_consistent() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    for _ in 0..3 {
        f.command(id, UserAction::Pause).unwrap();
        assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
        f.command(id, UserAction::Resume).unwrap();
        assert_eq!(f.engine.ready(None, 50).unwrap().items.len(), 1);
    }
    let mut after = 0;
    let mut events = vec![];
    loop {
        let WorkQueryResult::Events(page) = f
            .engine
            .query(WorkQuery::Events {
                work_id: id,
                after,
                limit: 2,
            })
            .unwrap()
        else {
            panic!("expected events")
        };
        events.extend(page.items);
        if let Some(next) = page.next {
            after = next;
        } else {
            break;
        }
    }
    assert_eq!(
        events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (1..=7).collect::<Vec<_>>()
    );
    assert!(matches!(
        f.engine.query(WorkQuery::List {
            phase: None,
            after: None,
            limit: 201
        }),
        Err(WorkError::LimitExceeded)
    ));
    assert!(matches!(
        f.engine.query(WorkQuery::List {
            phase: None,
            after: Some("invalid!".into()),
            limit: 1
        }),
        Err(WorkError::Invalid(_))
    ));
}

#[test]
fn list_filters_live_source_availability_and_preserves_bounded_continuation() {
    let f = Fixture::new();
    let withdrawn = f.create(CompletionPolicy::HumanReview);
    f.retract(f.view(withdrawn).spec.definition.goal);
    let queued = f.create(CompletionPolicy::HumanReview);
    // Make this work the newest entry even if the clock has not advanced.
    f.command(queued, UserAction::Pause).unwrap();
    f.command(queued, UserAction::Resume).unwrap();

    let mut after = None;
    let mut recovered = Vec::new();
    let mut saw_empty_page = false;
    loop {
        let WorkQueryResult::List(page) = f
            .engine
            .query(WorkQuery::List {
                phase: Some(WorkPhase::NeedsRecovery),
                after,
                limit: 1,
            })
            .unwrap()
        else {
            panic!("expected list")
        };
        if let Some(cursor) = &page.next {
            saw_empty_page |= page.items.is_empty();
            assert!(matches!(
                f.engine.query(WorkQuery::List {
                    phase: Some(WorkPhase::Queued),
                    after: Some(cursor.clone()),
                    limit: 1,
                }),
                Err(WorkError::Invalid(_))
            ));
        }
        recovered.extend(page.items);
        match page.next {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    assert!(saw_empty_page);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].work_id, withdrawn);
    assert_eq!(recovered[0].phase, f.view(withdrawn).phase);
    let WorkQueryResult::List(page) = f
        .engine
        .query(WorkQuery::List {
            phase: Some(WorkPhase::Queued),
            after: None,
            limit: 50,
        })
        .unwrap()
    else {
        panic!("expected list")
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].work_id, queued);
}

#[test]
fn storage_preflight_does_not_initialize_empty_or_repair_incomplete_work_storage() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = RuntimeStore::open(temp.path()).unwrap();
    let state = runtime.state();
    super::validate_existing_storage(state).unwrap();
    assert!(state
        .get(super::store::NAMESPACE, "meta/schema")
        .unwrap()
        .is_none());
    assert!(state
        .get("runtime.work_inbox_v1", "meta")
        .unwrap()
        .is_none());

    state
        .put(
            super::store::NAMESPACE,
            "work/orphan/current",
            serde_json::json!({"unrecognized":true}),
        )
        .unwrap();
    assert!(matches!(
        super::validate_existing_storage(state),
        Err(WorkError::Corrupt(_))
    ));
    assert!(state
        .get(super::store::NAMESPACE, "meta/schema")
        .unwrap()
        .is_none());
    assert!(state
        .get("runtime.work_inbox_v1", "meta")
        .unwrap()
        .is_none());

    state
        .apply(
            super::store::NAMESPACE,
            vec![mmdb::StateMutation::Delete {
                key: b"work/orphan/current".to_vec(),
                expected_revision: Some(1),
            }],
        )
        .unwrap();
    assert!(matches!(
        super::validate_existing_storage(state),
        Err(WorkError::Corrupt(_))
    ));
}

#[test]
fn future_work_schema_and_wrong_owner_are_rejected_before_work_commands() {
    let f = Fixture::new();
    assert!(matches!(
        WorkEngine::new(f.runtime.clone(), f.db.clone(), "someone-else"),
        Err(WorkError::Unauthorized)
    ));
    f.runtime
        .shared_state()
        .put(
            super::store::NAMESPACE,
            "meta/schema",
            serde_json::json!({"version": u32::MAX, "owner": "local-user"}),
        )
        .unwrap();
    assert!(matches!(
        WorkEngine::new(f.runtime.clone(), f.db.clone(), "local-user"),
        Err(WorkError::UnsupportedSchema(4_294_967_295))
    ));
}

#[test]
fn repeated_sources_without_new_processed_input_do_not_drive_an_endless_continuation() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let source = f.history(HistoryKind::Notice, None, vec![], "reference material");
    let first = f.start(id);
    let next = f.history(
        HistoryKind::Notice,
        Some(&first),
        vec![],
        "continue reading",
    );
    let mut report = f.report(
        &first,
        ReportNext::Continue { next_action: next },
        vec![source.clone()],
    );
    report.artifacts.clear();
    f.propose(&first, report).unwrap();
    f.finish(&first, RoundOutcome::Succeeded).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::Queued);
    let second = f.start(id);
    assert!(second.inputs.is_empty());
    let next = f.history(
        HistoryKind::Notice,
        Some(&second),
        vec![],
        "worded differently but no progress",
    );
    let mut report = f.report(
        &second,
        ReportNext::Continue { next_action: next },
        vec![source],
    );
    report.artifacts.clear();
    f.propose(&second, report).unwrap();
    f.finish(&second, RoundOutcome::Succeeded).unwrap();
    assert!(f.view(id).recovery.contains(&RecoveryReason::NoProgress));
    assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
}

#[test]
fn late_old_generation_report_is_history_and_does_not_seal_current_execution() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let old = f.start(id);
    let old_report = f.report(&old, ReportNext::Deliver, vec![]);
    f.finish(&old, RoundOutcome::Interrupted).unwrap();
    f.command(id, UserAction::Retry).unwrap();
    f.internal(
        id,
        InternalAction::Assign {
            session_id: format!("worker-{id}"),
            environment_id: None,
        },
    )
    .unwrap();
    let current = f.start(id);
    assert!(current.binding.assignment_generation > old.binding.assignment_generation);
    f.propose(&old, old_report).unwrap();
    let view = f.view(id);
    assert_eq!(view.active_run.as_deref(), Some(current.id.as_str()));
    assert_eq!(view.assignment, Some(current.binding));
    assert!(!view.execution_sealed);
    assert!(view.current_delivery.is_none());
    let WorkQueryResult::Events(page) = f
        .engine
        .query(WorkQuery::Events {
            work_id: id,
            after: 0,
            limit: 200,
        })
        .unwrap()
    else {
        panic!("expected events")
    };
    let event = page.items.last().unwrap();
    assert_eq!(event.kind, WorkEventKind::ReportProposed);
    assert_eq!(event.assignment, Some(old.binding));
    assert_eq!(event.run_id.as_deref(), Some(old.id.as_str()));
}

#[test]
fn resolving_one_recovery_cause_preserves_other_causes_and_human_pause() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    f.command(id, UserAction::Pause).unwrap();
    for reason in [
        RecoveryReason::UnknownEffects,
        RecoveryReason::EnvironmentChanged,
        RecoveryReason::AwaitingResume,
    ] {
        f.internal(id, InternalAction::RequireRecovery { reason })
            .unwrap();
    }
    let evidence = f.user("verified the actual effect").source;
    assert!(matches!(
        f.internal(
            id,
            InternalAction::ResolveRecovery {
                reason: RecoveryReason::AwaitingResume,
                evidence: evidence.clone()
            }
        ),
        Err(WorkError::Unauthorized)
    ));
    f.internal(
        id,
        InternalAction::ResolveRecovery {
            reason: RecoveryReason::UnknownEffects,
            evidence,
        },
    )
    .unwrap();
    let view = f.view(id);
    assert_eq!(view.phase, WorkPhase::Paused);
    assert!(view.recovery.contains(&RecoveryReason::EnvironmentChanged));
    f.command(id, UserAction::Resume).unwrap();
    assert_eq!(
        f.view(id).recovery,
        BTreeSet::from([RecoveryReason::EnvironmentChanged])
    );
    assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
}

#[test]
fn retraction_racing_acceptance_never_creates_a_stale_success() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let view = f.reviewable(id);
    let user = f.user("accept the visible delivery");
    let barrier = Arc::new(Barrier::new(3));
    let (engine, start) = (f.engine.clone(), barrier.clone());
    let request = WorkCommand {
        operation_id: OperationId::new(),
        work_id: id,
        expected_revision: view.revision,
        action: f.accept_action(&view),
    };
    let accept = std::thread::spawn(move || {
        start.wait();
        engine.command(&user, request)
    });
    let (db, start, source) = (
        f.db.clone(),
        barrier.clone(),
        view.spec.definition.goal.clone(),
    );
    let retract = std::thread::spawn(move || {
        let context = db
            .context(ContextAccess::new("local-user", Actor::User))
            .unwrap();
        start.wait();
        context.retract(OperationId::new(), source).unwrap();
    });
    barrier.wait();
    let result = accept.join().unwrap();
    retract.join().unwrap();
    let after = f.view(id);
    assert!(!after.sources_available);
    match result {
        Ok(_) => {
            assert_eq!(after.phase, WorkPhase::Completed);
            assert_eq!(after.revision, view.revision + 1);
        }
        Err(WorkError::SourceUnavailable(_)) => {
            assert_eq!(after.phase, WorkPhase::NeedsRecovery);
            assert_eq!(after.revision, view.revision);
            assert!(after.outcome.is_none());
        }
        other => panic!("unexpected acceptance result: {other:?}"),
    }
}

#[test]
fn distinct_works_share_a_gap_free_committed_change_cursor() {
    let f = Fixture::new();
    let barrier = Arc::new(Barrier::new(3));
    let mut threads = Vec::new();
    for index in 0..2 {
        let user = f.user(&format!("assignment {index}"));
        let request = CreateWork {
            operation_id: OperationId::new(),
            spec: f.spec(&user, CompletionPolicy::HumanReview),
            related_work: None,
        };
        let (engine, start) = (f.engine.clone(), barrier.clone());
        threads.push(std::thread::spawn(move || {
            start.wait();
            engine.create(&user, request).unwrap()
        }));
    }
    barrier.wait();
    let receipts = threads
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect::<Vec<_>>();
    assert_ne!(receipts[0].work_id, receipts[1].work_id);
    let WorkQueryResult::Events(page) = f
        .engine
        .query(WorkQuery::Changes {
            after: 0,
            limit: 200,
        })
        .unwrap()
    else {
        panic!("expected changes")
    };
    assert_eq!(
        page.items
            .iter()
            .map(|e| e.change_cursor)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    f.command(receipts[0].work_id, UserAction::Pause).unwrap();
    let ready = f.engine.ready(None, 50).unwrap();
    assert_eq!(ready.items.len(), 1);
    assert_eq!(ready.items[0].work_id, receipts[1].work_id);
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
fn follow_up_continues_settled_interruptions_and_waits_for_superseded_rounds() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let old = f.start(id);
    f.finish(&old, RoundOutcome::Interrupted).unwrap();
    let input = f.user("add detail only");
    f.command_as(
        id,
        &input,
        UserAction::FollowUp {
            spec: None,
            purpose: InputPurpose::Instruction,
            resume: false,
            answer: None,
        },
    )
    .unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::NeedsRecovery);
    let before = f.view(id);
    let input = f.user("increase budget and continue");
    let mut spec = before.spec.definition.clone();
    spec.mandate.budget.max_tokens = Some(300000);
    f.command_as(
        id,
        &input,
        UserAction::FollowUp {
            spec: Some(Box::new(spec)),
            purpose: InputPurpose::Instruction,
            resume: true,
            answer: None,
        },
    )
    .unwrap();
    let resumed = f.view(id);
    assert_eq!(resumed.revision, before.revision + 1);
    assert_eq!(resumed.phase, WorkPhase::Queued);
    assert_eq!(
        resumed.spec.definition.mandate.budget.max_model_calls,
        Some(20)
    );
    let running = f.start(id);
    let input = f.user("add another constraint and continue");
    let mut spec = f.view(id).spec.definition.clone();
    spec.constraints.push(input.source.clone());
    f.command_as(
        id,
        &input,
        UserAction::FollowUp {
            spec: Some(Box::new(spec)),
            purpose: InputPurpose::Instruction,
            resume: true,
            answer: None,
        },
    )
    .unwrap();
    assert!(f.view(id).active_run.is_some());
    assert!(f.engine.ready(None, 50).unwrap().items.is_empty());
    f.finish(&running, RoundOutcome::Interrupted).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::Queued);
    let running = f.start(id);
    let input = f.user("revise then continue, subject to later control");
    let mut spec = f.view(id).spec.definition.clone();
    spec.constraints.push(input.source.clone());
    f.command_as(
        id,
        &input,
        UserAction::FollowUp {
            spec: Some(Box::new(spec)),
            purpose: InputPurpose::Instruction,
            resume: true,
            answer: None,
        },
    )
    .unwrap();
    f.command(id, UserAction::Pause).unwrap();
    f.finish(&running, RoundOutcome::Interrupted).unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::Paused);
    f.internal(
        id,
        InternalAction::RequireRecovery {
            reason: RecoveryReason::UnknownEffects,
        },
    )
    .unwrap();
    let input = f.user("continue");
    f.command_as(
        id,
        &input,
        UserAction::FollowUp {
            spec: None,
            purpose: InputPurpose::Instruction,
            resume: true,
            answer: None,
        },
    )
    .unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::NeedsRecovery);
    assert!(f
        .view(id)
        .recovery
        .contains(&RecoveryReason::UnknownEffects));
}

#[path = "inbox_tests.rs"]
mod inbox_tests;

#[cfg(feature = "feature-work")]
#[path = "compatibility_tests.rs"]
mod compatibility_tests;

#[cfg(all(feature = "feature-work", feature = "feature-workspace-write"))]
#[path = "b1_tests.rs"]
mod b1_tests;
#[cfg(feature = "feature-work")]
#[path = "presentation_tests.rs"]
mod presentation_tests;
