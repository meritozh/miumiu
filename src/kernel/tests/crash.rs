//! Stop the async runtime just before or after a durable write, before
//! acknowledgement. A dropped Kernel must not flush, dispatch or settle.
use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::entry::{Ask, Outcome, ResourceClaim, ToolResult};
use serde_json::json;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::runtime::{Builder, Runtime};

pub(super) struct Cut {
    pub id: SessionId,
    pub before: Seq,
    pub cursor: CommitCursor,
    pub record: Record,
}

#[derive(Clone, Copy)]
pub(super) enum Boundary {
    Before(fn(&Entry) -> bool),
    After(fn(&Entry) -> bool),
}

pub(super) struct Interrupted {
    pub root: SessionId,
    pub request: Submission,
    pub receipt: Receipt,
    pub cut: Cut,
}

struct PausedStore {
    db: mmdb::Store,
    boundary: Boundary,
    reached: tokio::sync::mpsc::Sender<(Cut, mpsc::Sender<()>)>,
}

impl Store for PausedStore {
    auxiliary_writes!(db);

    fn snapshot(&self) -> mmdb::ReadView {
        self.db.snapshot()
    }

    fn purge(&self, sessions: &[(SessionId, u64)]) -> Result<CommitCursor, StoreError> {
        self.db.purge(sessions)
    }

    fn commit_tree(&self, batch: &[ChangeSet]) -> Result<CommitCursor, StoreError> {
        let (Boundary::Before(at) | Boundary::After(at)) = self.boundary;
        let Some((id, record)) = batch.iter().find_map(|c| {
            c.entries
                .iter()
                .find(|r| at(&r.entry))
                .map(|r| (c.session, r.clone()))
        }) else {
            return self.db.commit_tree(batch);
        };
        let view = self.snapshot();
        let (_, tip) = view.session_tip(id)?.unwrap();
        let (before, cursor, record) = match self.boundary {
            Boundary::After(_) => (tip, self.db.commit_tree(batch)?, record),
            Boundary::Before(_) => {
                let previous = view.records(id, tip - 1).next().unwrap()?;
                (tip - 1, view.cursor()?, previous)
            }
        };
        let (release, blocked) = mpsc::channel();
        let cut = Cut {
            id,
            before,
            cursor,
            record,
        };
        // Only the test holds the sender. It disconnects after runtime teardown.
        if self.reached.blocking_send((cut, release)).is_ok() {
            assert!(blocked.recv().is_err());
        }
        Err(StoreError::Io(std::io::Error::other(
            "lost commit acknowledgement",
        )))
    }
}

pub(super) fn runtime() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

pub(super) fn interrupt(
    path: &Path,
    drivers: Drivers,
    open: OpenSession,
    at: fn(&Entry) -> bool,
) -> Cut {
    let interrupted = interrupt_tree(path, drivers, open, Boundary::After(at));
    assert_eq!(interrupted.root, interrupted.cut.id);
    interrupted.cut
}

pub(super) fn interrupt_tree(
    path: &Path,
    drivers: Drivers,
    open: OpenSession,
    boundary: Boundary,
) -> Interrupted {
    let unpublished = u64::from(matches!(boundary, Boundary::After(_)));
    let (reached, mut waiting) = tokio::sync::mpsc::channel(1);
    let store = PausedStore {
        db: mmdb::Store::create(path).unwrap(),
        boundary,
        reached,
    };
    let (interrupted, release, thread, published) = {
        let runtime = runtime();
        let kernel = Kernel::start(store, drivers).unwrap();
        let (interrupted, release) = runtime.block_on(async {
            let id = kernel.open(open).await.unwrap();
            let request = input("inspect", WhenBusy::Reject);
            let receipt = kernel.submit(id, request.clone()).await.unwrap();
            let (cut, release) = tokio::time::timeout(Duration::from_secs(15), waiting.recv())
                .await
                .expect("writer did not reach the kill point")
                .unwrap();
            assert_eq!(
                kernel.writer.published.borrow().0 + unpublished,
                cut.cursor.0
            );
            (
                Interrupted {
                    root: id,
                    request,
                    receipt,
                    cut,
                },
                release,
            )
        });
        // Drop all actors and workers before releasing the blocked writer.
        // Neither Kernel::shutdown nor Kernel::reopen runs here.
        drop(runtime);
        (interrupted, release, kernel.thread, kernel.writer.published)
    };
    drop(release);
    thread.join().unwrap();
    assert_eq!(published.borrow().0 + unpublished, interrupted.cut.cursor.0);
    interrupted
}

pub(super) fn reopen(path: &Path, drivers: Drivers, cut: &Cut) -> Kernel {
    let db = mmdb::Store::open(path).unwrap();
    let snapshot = db.snapshot();
    assert_eq!(
        snapshot.cursor().unwrap(),
        cut.cursor,
        "extra write on drop"
    );
    assert_eq!(
        snapshot
            .records(cut.id, cut.before)
            .last()
            .unwrap()
            .unwrap(),
        cut.record
    );
    Kernel::start(db, drivers).unwrap()
}

struct DispatchProbe {
    host: Arc<dyn ToolHost>,
    invoked: AtomicBool,
}

#[async_trait::async_trait]
impl ToolHost for DispatchProbe {
    fn snapshot(&self, session: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>> {
        self.host.snapshot(session)
    }

    async fn invoke(&self, call: Invocation<'_>, stop: CancellationToken) -> Completion {
        self.invoked.store(true, Ordering::SeqCst);
        self.host.invoke(call, stop).await
    }
}

#[test]
fn kill_point_1_after_intent_before_tool_dispatch() {
    for (tool, args, execution, result) in [
        (
            "read",
            json!({"path":"note"}),
            Execution::Builtin,
            ToolResult::Interrupted,
        ),
        (
            "shell",
            json!({"command":"printf ran > marker"}),
            Execution::Shell,
            ToolResult::EffectUnknown,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let cwd = dir.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        std::fs::write(cwd.join("note"), "read me").unwrap();
        let model = MockModel::from_stream_turns([vec![Mock::tool_call("tool", tool, args)]]);
        let mut drivers = approvals::workspace(&cwd, model.clone());
        let probe = Arc::new(DispatchProbe {
            host: drivers.tools,
            invoked: AtomicBool::new(false),
        });
        drivers.tools = probe.clone();
        let cut = interrupt(&path, drivers.clone(), chat(&cwd), |entry| {
            matches!(entry, Entry::Intent(_))
        });
        let Entry::Intent(intent) = &cut.record.entry else {
            panic!()
        };
        assert_eq!(intent.policy.execution, execution);
        let kernel = reopen(&path, drivers, &cut);
        runtime().block_on(async {
            let mut watch = kernel.watch(cut.id, Some(cut.record.seq));
            let page = tokio::time::timeout(Duration::from_secs(10), watch.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(page.cursor.0, cut.cursor.0 + 1);
            let entries = &page.records;
            assert!(
                matches!(&entries[0].entry, Entry::Outcome {call,attempt:1,result:actual}
                if *call == intent.call && *actual == result)
            );
            assert!(matches!(
                entries.last().unwrap().entry,
                Entry::TurnEnd {
                    outcome: Outcome::Interrupted,
                    ..
                }
            ));
            let inbox = kernel.inbox(None).next().await.unwrap();
            let claims = kernel
                .reader
                .read(|db| Ok(db.claims().collect::<Result<Vec<_>, _>>()?))
                .await
                .unwrap();
            if execution == Execution::Shell {
                assert_eq!(entries.len(), 3);
                let [(gate, row)] = inbox.gates.as_slice() else {
                    panic!("{inbox:?}")
                };
                assert_eq!(row.session, cut.id);
                assert_eq!(
                    row.gate.ask,
                    Ask::ConfirmEffect {
                        call: intent.call,
                        claim: ResourceClaim::Unknown
                    }
                );
                assert!(matches!(entries[1].entry, Entry::Gate { gate: g, .. } if g == *gate));
                assert_eq!(
                    claims,
                    [mmdb::store::Claim {
                        session: cut.id,
                        turn: 1,
                        resource: ResourceClaim::Unknown
                    }]
                );
            } else {
                assert_eq!(entries.len(), 2);
                assert!(inbox.gates.is_empty());
                assert!(claims.is_empty());
            }
            assert_eq!(model.request_count(), 1);
            assert!(!cwd.join("marker").exists());
            kernel.shutdown().await.unwrap();
            assert!(!probe.invoked.load(Ordering::SeqCst));
        });
    }
}

#[test]
fn kill_point_4_after_commit_before_broadcast_replays_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let model =
        MockModel::from_stream_turns([vec![Mock::text("first")], vec![Mock::text("second")]]);
    let drivers = drivers(dir.path(), model.clone());
    let cut = interrupt(&path, drivers.clone(), chat(dir.path()), |entry| {
        matches!(entry, Entry::TurnEnd { .. })
    });
    assert!(cut.before > 0);
    let kernel = reopen(&path, drivers, &cut);
    runtime().block_on(async {
        // Session watches resume from a session sequence, not a global commit cursor.
        let mut watch = kernel.watch(cut.id, Some(cut.before));
        let page = tokio::time::timeout(Duration::from_secs(10), watch.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page.previous, Some(cut.before));
        assert_eq!(page.cursor, cut.cursor);
        assert_eq!(page.through, cut.before + 1);
        assert_eq!(page.records, [cut.record]);
        assert_eq!(model.request_count(), 1);
        kernel
            .submit(cut.id, input("go on", WhenBusy::Reject))
            .await
            .unwrap();
        let rest = through_turn(&mut watch, 2).await;
        assert_eq!(rest[0].seq, page.through + 1);
        assert!(rest.iter().all(|r| r.turn == 2));
        assert_eq!(model.request_count(), 2);
        kernel.shutdown().await.unwrap();
    });
}

pub(super) fn accepted(entry: &Entry) -> bool {
    matches!(entry, Entry::External {
        update: miumiu_core::entry::ExternalUpdate::Accepted { message_id }, ..
    } if !message_id.is_empty())
}

fn cut_prompt(boundary: Boundary, mode: miumiu_core::permission::InteractionMode) {
    use crate::agents::acp::peer::{Prompted, Script};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, agent) = external::peer(
        dir.path(),
        Script::answering([Prompted::UntilCancelled {
            chunk: "unfinished",
        }]),
    );
    let mut open = external::expert(dir.path());
    open.mode.interaction = mode;
    let Interrupted {
        root,
        request,
        receipt,
        cut,
    } = interrupt_tree(&path, drivers.clone(), open, boundary);
    assert_eq!(root, cut.id);
    match boundary {
        Boundary::Before(_) => assert!(matches!(cut.record.entry, Entry::ExternalPrompt { .. })),
        Boundary::After(_) => assert!(accepted(&cut.record.entry)),
    }
    let kernel = reopen(&path, drivers, &cut);
    runtime().block_on(async {
        let writable = mode != miumiu_core::permission::InteractionMode::Plan;
        restart::check_interrupted(&kernel, root, writable).await;
        let page = kernel.watch(root, None).next().await.unwrap();
        assert_eq!(page.cursor.0, cut.cursor.0 + 1);
        let (durable, recovered) = page.records.split_at(cut.record.seq as usize);
        assert!(!durable
            .iter()
            .any(|r| matches!(r.entry, Entry::Outcome { .. } | Entry::TurnEnd { .. })));
        assert_eq!(
            durable.iter().filter(|r| accepted(&r.entry)).count(),
            usize::from(matches!(boundary, Boundary::After(_)))
        );
        let intent = durable
            .iter()
            .find_map(|r| match &r.entry {
                Entry::Intent(i) => Some(i),
                _ => None,
            })
            .unwrap();
        assert!(matches!(recovered[0].entry,Entry::Outcome{call,..} if call==intent.call));
        let kernel = kernel.reopen(path).await.unwrap();
        assert_eq!(kernel.submit(root, request).await.unwrap(), receipt);
        let replay = kernel.watch(root, None).next().await.unwrap();
        assert_eq!(
            (replay.cursor, &replay.records),
            (page.cursor, &page.records)
        );
        kernel.shutdown().await.unwrap();
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.keys, [Some(intent.key.unwrap().0.to_string())]);
        assert_eq!(seen.prompts.len(), 1);
        assert_eq!(seen.new_sessions.len(), 1);
        assert!(seen.loaded.is_empty());
    });
}

#[test]
fn kill_point_2_after_acp_send_before_message_id_never_resends() {
    cut_prompt(
        Boundary::Before(accepted),
        miumiu_core::permission::InteractionMode::Default,
    );
}

#[test]
fn kill_point_3_after_message_id_before_outcome_recovers_by_mode() {
    use miumiu_core::permission::InteractionMode;
    for mode in [InteractionMode::Plan, InteractionMode::Default] {
        cut_prompt(Boundary::After(accepted), mode);
    }
}
