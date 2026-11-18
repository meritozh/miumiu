use super::tests::setup;
use super::*;
use crate::daemon::{client::OwnedRuntimeEvents, protocol::DaemonEventPayload};
use mmdb::native_memory::OperationId;
use std::time::Duration;

async fn position(stream: &mut OwnedRuntimeEvents, at_least: u64, inbox: u64) -> WorkSync {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(Ok(event)) = stream.recv().await {
                if let DaemonEventPayload::WorkChanged(sync) = event.payload {
                    if sync.change_cursor >= at_least && sync.inbox_revision >= inbox {
                        return sync;
                    }
                }
            } else {
                panic!("work stream ended before durable position");
            }
        }
    })
    .await
    .expect("work SSE must catch up, including an omitted commit wake")
}
async fn detail(client: &crate::daemon::client::DaemonClient, id: WorkId) -> WorkDetail {
    client
        .get_json(&format!("/v1/work-items/{id}/detail"), &[])
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_scope_reconnects_without_chat_and_repairs_lost_wake_with_read_only_receipts() {
    let (dir, runtime) = setup(true).await;
    let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
    let sessions = runtime.session_count().await;
    let mut events = server.client.owned_work_events().await.unwrap();
    let initial = position(&mut events, 0, 0).await;
    assert_eq!(runtime.session_count().await, sessions);
    let request = WorkCreateRequest {
        operation_id: OperationId::new(),
        related_work: None,
        related_artifacts: vec![],
        spec: ResearchSpec {
            personal_goal: None,
            harness: Default::default(),
            coding: None,
            goal: "Read the bounded source".into(),
            requirements: vec!["A saved report".into()],
            constraints: vec![],
            directories: vec![dir.path().canonicalize().unwrap()],
            web_origins: vec![],
            completion: CompletionPolicy::HumanReview,
            budget: WorkBudget {
                max_model_calls: Some(1),
                ..Default::default()
            },
        },
    };
    let receipt = server.client.work_create(&request).await.unwrap();
    let id = receipt.work_id;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let current = detail(&server.client, id).await;
            if current.view.pause.is_some() && current.view.active_run.is_none() {
                break;
            }
            if current.view.pause.is_none() {
                let command = WorkCommandRequest {
                    operation_id: OperationId::new(),
                    expected_revision: current.view.revision,
                    text: "Pause the isolated test".into(),
                    action: WorkUserAction::Pause,
                };
                let _ = server.client.work_command(id, &command).await;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let before = detail(&server.client, id).await;
    position(
        &mut events,
        before.sync.change_cursor,
        before.sync.inbox_revision,
    )
    .await;
    let guarded = WorkCommandRequest {
        operation_id: OperationId::new(),
        expected_revision: before.view.revision,
        text: "Must not enter the wrong store".into(),
        action: WorkUserAction::Append {
            purpose: InputPurpose::Material,
        },
    };
    let wrong_store = WorkStoreBinding {
        store_identity: "different-store".into(),
        minimum_change_cursor: 0,
    };
    assert!(server
        .client
        .work_command_at(id, &guarded, &wrong_store)
        .await
        .is_err());
    let ahead = WorkStoreBinding {
        store_identity: before.sync.store_identity.clone(),
        minimum_change_cursor: before.sync.change_cursor + 100,
    };
    assert!(server
        .client
        .work_command_at(id, &guarded, &ahead)
        .await
        .is_err());
    let unadmitted: WorkOperationStatus = server
        .client
        .get_json(
            &format!("/v1/work-operations/{}", guarded.operation_id),
            &[],
        )
        .await
        .unwrap();
    assert!(matches!(unadmitted, WorkOperationStatus::Unknown));
    assert_eq!(detail(&server.client, id).await.view, before.view);
    runtime
        .work()
        .unwrap()
        .engine
        .store
        .fail_commit_ack
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let command = WorkCommandRequest {
        operation_id: OperationId::new(),
        expected_revision: before.view.revision,
        text: "An additional source while paused".into(),
        action: WorkUserAction::Append {
            purpose: InputPurpose::Material,
        },
    };
    assert!(server.client.work_command(id, &command).await.is_err());
    let status: WorkOperationStatus = server
        .client
        .get_json(
            &format!("/v1/work-operations/{}", command.operation_id),
            &[],
        )
        .await
        .unwrap();
    let WorkOperationStatus::Accepted { receipt: append } = status else {
        panic!("committed command must have a read-only receipt")
    };
    let repaired = position(&mut events, append.change_cursor, 0).await;
    assert_eq!(repaired.store_identity, initial.store_identity);
    let frozen = detail(&server.client, id).await;
    assert!(frozen.view.pause.is_some());
    assert_eq!(frozen.view.revision, append.revision);
    let unknown: WorkOperationStatus = server
        .client
        .get_json(&format!("/v1/work-operations/{}", OperationId::new()), &[])
        .await
        .unwrap();
    assert!(matches!(unknown, WorkOperationStatus::Unknown));
    let notifications: WorkNotifications = server
        .client
        .get_json("/v1/work-notifications", &[("unread", "true".into())])
        .await
        .unwrap();
    assert!(notifications
        .page
        .items
        .iter()
        .any(|n| n.work_id == id && n.kind == NotificationKind::Created));
    let read = server
        .client
        .read_work_notifications(&ReadNotifications::Through {
            high_water: notifications.high_water,
        })
        .await
        .unwrap();
    position(&mut events, append.change_cursor, read.sync.inbox_revision).await;
    assert_eq!(detail(&server.client, id).await.view, frozen.view);
    assert!(
        tokio::time::timeout(Duration::from_millis(5200), events.recv())
            .await
            .is_err(),
        "unchanged work scope must stay quiet across its repair interval"
    );
    events.shutdown().await;
    let mut reopened = server.client.owned_work_events().await.unwrap();
    let reconnected = position(
        &mut reopened,
        append.change_cursor,
        read.sync.inbox_revision,
    )
    .await;
    assert_eq!(reconnected, read.sync);
    assert_eq!(runtime.session_count().await, sessions);
    let summaries: WorkSummaries = server
        .client
        .get_json("/v1/work-items/summaries", &[("limit", "1".into())])
        .await
        .unwrap();
    assert_eq!(summaries.page.items[0].goal.text, request.spec.goal);
    let record: ContentRecord = server
        .client
        .post_json(
            &format!("/v1/work-items/{id}/content/metadata"),
            &frozen.goal.pin,
        )
        .await
        .unwrap();
    assert_eq!(
        record.bytes,
        serde_json::to_vec(&serde_json::json!({"text": request.spec.goal}))
            .unwrap()
            .len()
    );
    let text: mmdb::context::PayloadPage = server
        .client
        .post_json(
            &format!("/v1/work-items/{id}/content/text"),
            &crate::daemon::work_wire::ContentRequest {
                pin: frozen.goal.pin.clone(),
                offset: 0,
                limit: 1024,
            },
        )
        .await
        .unwrap();
    assert_eq!(text.bytes, request.spec.goal.as_bytes());
    reopened.shutdown().await;
    drop(server);
    runtime.shutdown(Duration::from_secs(5)).await.unwrap();
}
