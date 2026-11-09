use super::*;
use crate::work::{NotificationKind, NotificationState, NotificationTarget, ReadNotifications};

fn inbox(f: &Fixture) -> crate::work::WorkNotifications {
    f.engine
        .store
        .inbox
        .list(&f.engine.store, false, None, 200)
        .unwrap()
}

#[test]
fn notification_commits_once_with_work_even_when_ack_is_lost() {
    let f = Fixture::new();
    let user = f.user("persistent acceptance");
    let request = CreateWork {
        operation_id: OperationId::new(),
        spec: f.spec(&user, CompletionPolicy::HumanReview),
        related_work: None,
    };
    f.engine
        .store
        .fail_commit_ack
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        f.engine.create(&user, request.clone()),
        Err(WorkError::CommitUnknown { .. })
    ));
    let receipt = f
        .engine
        .store
        .operation_receipt(request.operation_id)
        .unwrap()
        .unwrap();
    let first = inbox(&f);
    assert_eq!(first.page.items.len(), 1);
    assert_eq!(first.page.items[0].work_id, receipt.work_id);
    assert_eq!(first.page.items[0].work_revision, receipt.revision);
    assert_eq!(first.sync.change_cursor, receipt.change_cursor);
    assert_eq!(f.engine.create(&user, request).unwrap(), receipt);
    assert_eq!(inbox(&f).sync, first.sync);
    let f = f.reopen();
    assert_eq!(inbox(&f).sync, first.sync);
    assert_eq!(inbox(&f).unread_count, 1);
}

#[test]
fn report_proposal_does_not_notify_and_human_acceptance_does_not_duplicate_completion() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let round = f.start(id);
    f.propose(&round, f.report(&round, ReportNext::Deliver, vec![]))
        .unwrap();
    assert_eq!(inbox(&f).page.items.len(), 1);
    f.finish(&round, RoundOutcome::Succeeded).unwrap();
    let before = inbox(&f);
    assert_eq!(before.page.items[0].kind, NotificationKind::Reviewable);
    let view = f.view(id);
    f.command(id, f.accept_action(&view)).unwrap();
    let after = inbox(&f);
    assert_eq!(after.page.items.len(), 2);
    assert_eq!(after.page.items[0].state, NotificationState::Resolved);
    assert_eq!(after.unread_count, 1);
    let auto = f.create(CompletionPolicy::OnDelivery);
    f.reviewable(auto);
    let after = inbox(&f);
    assert_eq!(after.page.items[0].kind, NotificationKind::Completed);
    assert!(!after
        .page
        .items
        .iter()
        .any(|n| n.work_id == auto && n.kind == NotificationKind::Reviewable));
}

#[test]
fn question_read_is_independent_of_answer_and_pause() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    let round = f.start(id);
    let question = f.history(
        HistoryKind::AssistantMessage,
        Some(&round),
        vec![],
        "Which source?",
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
    f.command(id, UserAction::Pause).unwrap();
    let before = f.view(id);
    let notice = inbox(&f).page.items[0].clone();
    assert!(matches!(
        notice.target,
        NotificationTarget::Attention { revision: 1, .. }
    ));
    let inbox_revision = inbox(&f).sync.inbox_revision;
    let result = f
        .engine
        .store
        .inbox
        .mark_read(
            &f.engine.store,
            &ReadNotifications::Ids {
                ids: vec![notice.id],
            },
        )
        .unwrap();
    assert_eq!(f.view(id), before);
    assert!(result.sync.inbox_revision > inbox_revision);
    f.command(
        id,
        UserAction::Answer {
            attention: before.attention.unwrap(),
            expected_attention_revision: 1,
        },
    )
    .unwrap();
    assert_eq!(f.view(id).phase, WorkPhase::Paused);
    assert_eq!(inbox(&f).page.items[0].state, NotificationState::Resolved);
    assert!(inbox(&f).page.items[0].read_at_ms.is_some());
}

#[test]
fn read_all_bound_preserves_late_arrivals_and_failed_command_keeps_notification_state() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    f.reviewable(id);
    let before = inbox(&f);
    let user = f.user("stale cancellation");
    let rejected = f.engine.command(
        &user,
        WorkCommand {
            operation_id: OperationId::new(),
            work_id: id,
            expected_revision: 1,
            action: UserAction::Cancel,
        },
    );
    assert!(matches!(rejected, Err(WorkError::RevisionConflict { .. })));
    assert_eq!(inbox(&f).sync, before.sync);
    let later = f.create(CompletionPolicy::HumanReview);
    let old_work = f.view(id);
    f.engine
        .store
        .inbox
        .mark_read(
            &f.engine.store,
            &ReadNotifications::Through {
                high_water: before.high_water,
            },
        )
        .unwrap();
    let unread = f
        .engine
        .store
        .inbox
        .list(&f.engine.store, true, None, 200)
        .unwrap();
    assert_eq!(unread.unread_count, 1);
    assert_eq!(unread.page.items[0].work_id, later);
    assert_eq!(f.view(id), old_work);
    f.command(id, UserAction::Cancel).unwrap();
    assert!(inbox(&f).page.items.iter().any(|n| n.work_id == id
        && n.kind == NotificationKind::Reviewable
        && n.state == NotificationState::Superseded));
}

#[test]
fn first_enable_only_backfills_current_pending_facts() {
    let f = Fixture::new();
    let review = f.create(CompletionPolicy::HumanReview);
    f.reviewable(review);
    let completed = f.create(CompletionPolicy::OnDelivery);
    f.reviewable(completed);
    f.create(CompletionPolicy::HumanReview);
    let old_identity = inbox(&f).sync.store_identity;
    let legacy = Arc::new(RuntimeStore::open(f.dir.path().join("legacy-state")).unwrap());
    let rows = f
        .runtime
        .shared_state()
        .scan_prefix(crate::work::store::NAMESPACE, "", 10000)
        .unwrap();
    legacy
        .shared_state()
        .apply(
            crate::work::store::NAMESPACE,
            rows.into_iter()
                .map(|row| mmdb::StateMutation::Put {
                    key: row.key,
                    value: row.value,
                    expected_revision: Some(0),
                })
                .collect(),
        )
        .unwrap();
    // Preserve each work row's CAS revision as an old StateStore would.
    for id in [review, completed] {
        let work = f.engine.store.work(id).unwrap();
        let key = crate::work::store::work_key(id);
        for expected in 1..work.revision {
            legacy
                .shared_state()
                .apply(
                    crate::work::store::NAMESPACE,
                    vec![mmdb::StateMutation::Put {
                        key: key.as_bytes().to_vec(),
                        value: serde_json::to_value(&work).unwrap(),
                        expected_revision: Some(expected),
                    }],
                )
                .unwrap();
        }
    }
    let engine = WorkEngine::new(legacy, f.db.clone(), "local-user").unwrap();
    let page = engine
        .store
        .inbox
        .list(&engine.store, false, None, 200)
        .unwrap();
    assert_ne!(page.sync.store_identity, old_identity);
    assert_eq!(page.page.items.len(), 1);
    assert_eq!(page.page.items[0].work_id, review);
    assert_eq!(page.page.items[0].kind, NotificationKind::Reviewable);
    engine.store.inbox.initialize(&engine.store).unwrap();
    assert_eq!(
        engine
            .store
            .inbox
            .list(&engine.store, false, None, 200)
            .unwrap()
            .sync,
        page.sync
    );
}

#[test]
fn recovery_notification_repeats_only_for_a_new_fact() {
    let f = Fixture::new();
    let id = f.create(CompletionPolicy::HumanReview);
    f.internal(
        id,
        InternalAction::RequireRecovery {
            reason: RecoveryReason::Interrupted,
        },
    )
    .unwrap();
    let before = inbox(&f);
    f.command(id, UserAction::Pause).unwrap();
    assert_eq!(inbox(&f).high_water, before.high_water);
    f.command(id, UserAction::Retry).unwrap();
    assert_eq!(inbox(&f).page.items[0].state, NotificationState::Resolved);
    f.internal(
        id,
        InternalAction::RequireRecovery {
            reason: RecoveryReason::Interrupted,
        },
    )
    .unwrap();
    assert_eq!(inbox(&f).high_water, before.high_water + 1);
    assert_ne!(inbox(&f).page.items[0].target, before.page.items[0].target);
}
