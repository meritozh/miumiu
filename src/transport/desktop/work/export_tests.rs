use super::*;
use axum::{extract::State, routing::post, Json, Router};
use mmdb::{
    context::{ContextRef, RecordKind, RecordPin},
    native_memory::EraId,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Clone)]
struct Source {
    bytes: Arc<Vec<u8>>,
    pin: RecordPin,
    entered: Arc<tokio::sync::Notify>,
    hold: Arc<AtomicBool>,
}
async fn content(
    State(source): State<Source>,
    Json(request): Json<ContentRequest>,
) -> Json<PayloadPage> {
    assert_eq!(
        request.pin, source.pin,
        "every page must read the frozen version"
    );
    source.entered.notify_one();
    if source.hold.load(Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
    let start = request.offset as usize;
    let end = (start + request.limit).min(source.bytes.len());
    Json(PayloadPage {
        bytes: source.bytes[start..end].to_vec(),
        next_offset: (end < source.bytes.len()).then_some(end as u64),
        total_bytes: source.bytes.len() as u64,
    })
}

#[tokio::test]
async fn exact_export_publishes_only_complete_content_and_removes_cancelled_or_failed_temporary_files(
) {
    let dir = tempfile::tempdir().unwrap();
    let bytes = Arc::new("分页导出🦀\n".repeat(20000).into_bytes());
    let pin = RecordPin {
        record: ContextRef {
            era: EraId::new(),
            owner: "fixture".into(),
            kind: RecordKind::Object,
            id: ulid::Ulid::new(),
        },
        revision: 7,
    };
    let source = Source {
        bytes: bytes.clone(),
        pin: pin.clone(),
        entered: Arc::new(tokio::sync::Notify::new()),
        hold: Arc::new(AtomicBool::new(false)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client =
        DaemonClient::connected_for_test(listener.local_addr().unwrap().port(), "fixture".into());
    let router = Router::new()
        .route("/v1/work-items/{id}/content", post(content))
        .with_state(source.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let work = WorkId::new();
    let record = ContentRecord {
        pin,
        work_id: Some(work),
        binding: None,
        run_id: None,
        kind: crate::work::ContentKind::Report,
        sha256: format!("{:x}", Sha256::digest(bytes.as_slice())),
        bytes: bytes.len(),
        sources: vec![],
        saved_at_ms: 1,
    };
    let target = dir.path().join("report.md");
    save(&client, work, &record, &target, false).await.unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), *bytes);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(save(&client, work, &record, &target, false).await.is_err());
    let mut wrong = record.clone();
    wrong.sha256 = "00".repeat(32);
    let failed = dir.path().join("bad.md");
    assert!(save(&client, work, &wrong, &failed, false).await.is_err());
    assert!(!failed.exists());
    std::fs::write(&target, b"keep this file").unwrap();
    assert!(save(&client, work, &wrong, &target, true).await.is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep this file");
    save(&client, work, &record, &target, true).await.unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), *bytes);
    source.hold.store(true, Ordering::SeqCst);
    // Drain a possible permit from the earlier completed read.
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(1),
        source.entered.notified(),
    )
    .await;
    let cancel_target = dir.path().join("cancelled.md");
    let task = tokio::spawn({
        let client = client.clone();
        let record = record.clone();
        let target = cancel_target.clone();
        async move { save(&client, work, &record, &target, false).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), source.entered.notified())
        .await
        .unwrap();
    task.abort();
    let _ = task.await;
    assert!(!cancel_target.exists());
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "failed/cancelled exports leave no temporary or final file"
    );
    server.abort();
    let _ = server.await;
}
