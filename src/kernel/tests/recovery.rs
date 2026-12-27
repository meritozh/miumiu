use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::entry::{Answer, Ask, Outcome, ToolResult};
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn reopen_pairs_a_durable_intent_without_dispatch_and_quarantines_only_writes() {
    for resolution in [
        None,
        Some(Resolution::Applied),
        Some(Resolution::Absent),
        Some(Resolution::AbandonedWithRisk),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let fault = FaultStore {
            inner: mmdb::Store::create(&path).unwrap(),
            fail: Box::new(|batch| {
                batch
                    .iter()
                    .flat_map(|c| &c.entries)
                    .any(|r| matches!(r.entry, Entry::Intent(_)))
            }),
            after_write: true,
        };
        let echo = Arc::new(if resolution.is_some() {
            Echo::default()
        } else {
            Echo::read()
        });
        let model = MockModel::from_stream_turns([vec![Mock::tool_call(
            "x",
            "echo",
            serde_json::json!({"text":"never"}),
        )]]);
        let kernel = Kernel::start(
            fault,
            Drivers {
                tools: echo.clone(),
                ..drivers(dir.path(), model.clone())
            },
        )
        .unwrap();
        let id = kernel.open(chat(dir.path())).await.unwrap();
        kernel
            .submit(id, input("go", WhenBusy::Reject))
            .await
            .unwrap();
        timeout(Duration::from_secs(5), kernel.supervisor.root.cancelled())
            .await
            .unwrap();
        let kernel = kernel.reopen(path.clone()).await.unwrap();
        let page = kernel.watch(id, None).next().await.unwrap();
        assert!(matches!(
            page.records.last().unwrap().entry,
            Entry::TurnEnd {
                outcome: Outcome::Interrupted,
                ..
            }
        ));
        let expected = if resolution.is_some() {
            ToolResult::EffectUnknown
        } else {
            ToolResult::Interrupted
        };
        assert!(page.records.iter().any(
            |r| matches!(&r.entry, Entry::Outcome { attempt:1, result, .. } if *result == expected)
        ));
        let kernel = kernel.reopen(path).await.unwrap();
        assert_eq!(model.request_count(), 1);
        assert!(echo.calls.lock().unwrap().is_empty());
        let mut watch = kernel.inbox(Some(CommitCursor(u64::MAX)));
        let reset = watch.next().await.unwrap();
        assert_eq!(reset.previous, None);
        assert_eq!(reset.cursor, page.cursor);
        assert_eq!(reset.gates.len(), usize::from(resolution.is_some()));
        assert_eq!(
            kernel
                .reader
                .read(|db| Ok(db.claims().count()))
                .await
                .unwrap(),
            reset.gates.len()
        );
        if let Some(resolution) = resolution {
            let (gate, row) = &reset.gates[0];
            assert_eq!((row.root, row.session), (id, id));
            assert!(matches!(row.gate.ask, Ask::ConfirmEffect { .. }));
            assert!(matches!(
                kernel.resolve(*gate, " ".into(), resolution).await,
                Err(Error::Rejected(Rejection::InvalidAnswer))
            ));
            kernel
                .resolve(*gate, "checked".into(), resolution)
                .await
                .unwrap();
            assert!(matches!(
                kernel.resolve(*gate, "again".into(), resolution).await,
                Err(Error::Rejected(Rejection::StaleGate))
            ));
            let delta = watch.next().await.unwrap();
            assert_eq!(delta.previous, Some(page.cursor));
            assert_eq!(
                delta.gates[0].1.gate.answer,
                Some(Answer::Resolved {
                    evidence: "checked".into(),
                    resolution
                })
            );
            assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
            assert_eq!(
                kernel
                    .reader
                    .read(|db| Ok(db.claims().count()))
                    .await
                    .unwrap(),
                0
            );
        }
        kernel.shutdown().await.unwrap();
    }
}

struct RefuseTree {
    inner: mmdb::Store,
    root: SessionId,
}

impl Store for RefuseTree {
    auxiliary_writes!(inner);

    fn snapshot(&self) -> mmdb::ReadView {
        self.inner.snapshot()
    }

    fn commit_tree(&self, batch: &[ChangeSet]) -> Result<CommitCursor, StoreError> {
        if batch.iter().any(|change| change.session == self.root) {
            return Err(StoreError::ClaimConflict);
        }
        self.inner.commit_tree(batch)
    }

    fn purge(&self, sessions: &[(SessionId, u64)]) -> Result<CommitCursor, StoreError> {
        self.inner.purge(sessions)
    }
}

#[tokio::test]
async fn recovery_fences_only_the_refused_tree_and_retries_on_reopen() {
    use miumiu_core::decide::{decide, Command, Supplied};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let drivers = drivers(dir.path(), MockModel::default());
    let kernel = Kernel::start(mmdb::Store::create(&path).unwrap(), drivers.clone()).unwrap();
    let root = kernel.open(chat(dir.path())).await.unwrap();
    let other = kernel.open(chat(dir.path())).await.unwrap();
    kernel.shutdown().await.unwrap();
    let inner = mmdb::Store::open(&path).unwrap();
    for id in [root, other] {
        let view = inner.snapshot().session(id).unwrap().unwrap();
        let start = decide(
            &view,
            Command::Submit(input("work", WhenBusy::Reject)),
            &Supplied {
                now_ms: 1,
                ids: Default::default(),
            },
        )
        .unwrap();
        inner.commit(&start).unwrap();
    }
    let before = inner.snapshot().cursor().unwrap();
    let kernel = Kernel::start(RefuseTree { inner, root }, drivers).unwrap();
    let page = kernel.watch(other, None).next().await.unwrap();
    assert_eq!(page.cursor.0, before.0 + 1);
    delegation::ended(&page.records, Outcome::Interrupted);
    assert!(matches!(kernel.stop(root).await, Err(Error::RecoveryBlocked(id)) if id == root));
    assert_eq!(
        kernel.watch(root, None).next().await.unwrap().records.len(),
        1
    );
    let kernel = kernel.reopen(path).await.unwrap();
    let page = kernel.watch(root, None).next().await.unwrap();
    assert_eq!(page.cursor.0, before.0 + 2);
    delegation::ended(&page.records, Outcome::Interrupted);
    kernel.shutdown().await.unwrap();
}
