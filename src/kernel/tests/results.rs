//! External results are native log records. A purge revokes the audience of
//! an in-flight external answer, even if the peer already finished its work.
use super::*;
use crate::{
    agents::acp::peer::{Asking, Prompted, Script},
    llm::providers::mock::MockStreamEvent as Mock,
};
use acp_core::schema as v2;
use delegation::{child, ended, expert_call};
use external::{answer, expert, peer};
use miumiu_contracts::harness::NativeBinding;
use miumiu_core::{
    brief::{brief, Bounds, Brief, Disclosure, Export, Goal, Purpose, SourcePin},
    entry::{ContextKind, ModelItem, Outcome, ToolResult},
    permission::InteractionMode,
    render::render,
    session::BlobRef,
};
use ports::{ExternalAgent, ExternalEnd, ExternalSpec, ExternalTarget, Observed, Probe};
use serde_json::json;
use tokio::{
    sync::mpsc,
    time::{timeout, Duration},
};

pub(super) fn answers(rows: &[Record]) -> Vec<&str> {
    rows.iter()
        .filter_map(|r| match &r.entry {
            Entry::Model { items, .. } => Some(items),
            _ => None,
        })
        .flatten()
        .filter_map(|item| match item {
            ModelItem::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

pub(super) async fn purge(kernel: &Kernel, id: SessionId) {
    let preview = kernel.purge(id, None).await.unwrap();
    assert!(preview.blocked.is_empty());
    let report = kernel.purge(id, Some(preview.digest)).await.unwrap();
    assert!(report.purged && report.visibility_epoch > preview.visibility_epoch);
}

pub(super) async fn submit(kernel: &Kernel, id: SessionId, text: &str, turn: u64) -> Vec<Record> {
    kernel
        .submit(id, input(text, WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), turn).await;
    let rows: Vec<_> = rows.into_iter().filter(|r| r.turn == turn).collect();
    ended(&rows, Outcome::Completed);
    rows
}

/// Let the real scripted ACP transport finish before releasing its typed
/// result. The custom peer has no vendor usage extension, so report usage
/// on the port separately.
struct HeldAnswer {
    driver: Arc<dyn ExternalAgent>,
    ready: Notify,
    release: Notify,
}

impl HeldAnswer {
    fn bind(drivers: &mut Drivers) -> Arc<Self> {
        let held = Arc::new(Self {
            driver: drivers.external.remove("peer").unwrap(),
            ready: Notify::new(),
            release: Notify::new(),
        });
        drivers.external.insert("peer".into(), held.clone());
        held
    }

    async fn wait(&self) {
        timeout(Duration::from_secs(10), self.ready.notified())
            .await
            .unwrap();
    }
}

#[async_trait::async_trait]
impl ExternalAgent for HeldAnswer {
    async fn probe(&self, target: &ExternalTarget) -> anyhow::Result<Probe> {
        self.driver.probe(target).await
    }
    async fn prompt(
        &self,
        spec: &ExternalSpec,
        binding: Option<&NativeBinding>,
        input: Disclosure,
        events: mpsc::Sender<Observed>,
        stop: CancellationToken,
    ) -> anyhow::Result<ExternalEnd> {
        let end = self
            .driver
            .prompt(spec, binding, input, events.clone(), stop)
            .await?;
        assert!(matches!(&end,ExternalEnd::Answered{text,..} if text=="reviewed"));
        events
            .send(Observed::Usage {
                input_tokens: 3,
                output_tokens: 4,
            })
            .await
            .unwrap();
        self.ready.notify_one();
        self.release.notified().await;
        Ok(end)
    }
}

#[tokio::test]
async fn an_answer_from_a_driver_outside_the_daemon_is_projected_into_its_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (mut drivers, agent) = peer(dir.path(), Script::answering([answer("reviewed")]));
    let held = HeldAnswer::bind(&mut drivers);
    drivers.tools = Arc::new(children::Family::default());
    drivers.model = Arc::new(MockModel::from_stream_turns([
        vec![expert_call()],
        vec![Mock::text("done")],
    ]));
    let store = FaultStore {
        inner: mmdb::Store::create(dir.path().join("store")).unwrap(),
        fail: Box::new(|batch| {
            if batch
                .iter()
                .flat_map(|c| &c.entries)
                .any(|r| matches!(r.entry, Entry::ChildEnd { .. }))
            {
                let [finished, returned] = batch else {
                    panic!("split return")
                };
                assert_eq!(answers(&finished.entries), ["reviewed"]);
                assert!(
                    matches!(finished.entries.last().unwrap().entry,Entry::TurnEnd{outcome:Outcome::Completed,usage} if usage.total_tokens==Some(7))
                );
                assert!(finished.turn.as_ref().unwrap().claims.is_empty());
                assert!(
                    matches!(&returned.entries[0].entry,Entry::ChildEnd{outcome:Outcome::Completed,summary,..} if summary=="Unverified external report\nreviewed")
                );
            }
            false
        }),
        after_write: false,
    };
    let kernel = Kernel::start(store, drivers).unwrap();
    let root = kernel.open(control::required(dir.path())).await.unwrap();
    kernel
        .submit(root, input("inspect", WhenBusy::Reject))
        .await
        .unwrap();
    held.wait().await;
    let page = kernel.watch(root, None).next().await.unwrap();
    let id = child(&page.records).0;
    assert!(answers(&kernel.watch(id, None).next().await.unwrap().records).is_empty());
    held.release.notify_one();
    let rows = through_turn(&mut kernel.watch(root, None), 1).await;
    ended(&rows, Outcome::Completed);
    assert_eq!(
        rows.iter()
            .filter(|r| matches!(r.entry, Entry::ChildEnd { .. }))
            .count(),
        1
    );
    let page = kernel.watch(id, None).next().await.unwrap();
    assert_eq!(answers(&page.records), ["reviewed"]);
    assert!(
        matches!(page.records.last().unwrap().entry,Entry::TurnEnd{usage,..} if (usage.input_tokens,usage.output_tokens)==(Some(3),Some(4)))
    );
    assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_fork_shows_the_answer_a_driver_outside_the_daemon_gave() {
    let dir = tempfile::tempdir().unwrap();
    const LINE: &str = "A long line of evidence from the expert, forwarded exactly once.\n";
    const BLOCK: &str = concat!(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    );
    let mut chunks = vec![BLOCK; 144];
    chunks.push(LINE);
    let text = chunks.concat();
    assert!(text.len() > 32 * 1024);
    let (drivers, agent) = peer(
        dir.path(),
        Script::answering([Prompted::Answer {
            chunks,
            stop: v2::StopReason::EndTurn,
        }]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let rows = submit(&kernel, id, "inspect", 1).await;
    assert_eq!(answers(&rows), [text.as_str()]);
    let fork = kernel.fork(id, rows.last().unwrap().seq).await.unwrap();
    let copy = kernel.watch(fork, None).next().await.unwrap();
    assert_eq!(copy.records, rows);
    let plan = kernel
        .reader
        .read(move |db| {
            Ok(render(
                &db.head(fork)?.unwrap(),
                &db.session(fork)?.unwrap().window,
            ))
        })
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_string(&plan)
            .unwrap()
            .matches("A long line")
            .count(),
        1
    );
    assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
    kernel.shutdown().await.unwrap();
}

fn package(rows: &[Record]) -> BlobRef {
    rows.iter()
        .find_map(|r| match r.entry {
            Entry::ExternalPrompt { package, .. } => Some(package),
            _ => None,
        })
        .unwrap()
}

async fn refs(kernel: &Kernel, blob: BlobRef, expected: u64) {
    kernel
        .reader
        .read(move |db| {
            assert_eq!(db.blob_refcount(blob)?, expected);
            assert_eq!(db.blob(blob)?.is_some(), expected > 0);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn forgetting_a_session_drops_its_answers_and_projections_but_not_shared_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, _) = peer(
        dir.path(),
        Script::answering([answer("same"), answer("private"), answer("same")]),
    );
    let kernel = Kernel::start(mmdb::Store::create(&path).unwrap(), drivers).unwrap();
    let a = kernel.open(expert(dir.path())).await.unwrap();
    let b = kernel.open(expert(dir.path())).await.unwrap();
    let shared = package(&submit(&kernel, a, "common", 1).await);
    let own = package(&submit(&kernel, a, "one only", 2).await);
    let kept = submit(&kernel, b, "common", 1).await;
    assert_eq!(shared, package(&kept));
    refs(&kernel, shared, 2).await;
    purge(&kernel, a).await;
    let kernel = kernel.reopen(path).await.unwrap();
    assert!(matches!(kernel.purge(a, None).await, Err(Error::NotFound)));
    kernel
        .reader
        .read(move |db| {
            assert!(
                db.session(a)?.is_none() && db.turn(a, 1)?.is_none() && db.turn(a, 2)?.is_none()
            );
            assert!(db.records(a, 0).next().is_none());
            Ok(())
        })
        .await
        .unwrap();
    refs(&kernel, own, 0).await;
    refs(&kernel, shared, 1).await;
    assert_eq!(kernel.watch(b, None).next().await.unwrap().records, kept);
    purge(&kernel, b).await;
    refs(&kernel, shared, 0).await;
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_answer_sessions_shared_goes_with_the_last_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let (drivers, _) = peer(
        dir.path(),
        Script::answering([answer("same"), answer("same")]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    for first in [0, 2] {
        let root = kernel.open(expert(dir.path())).await.unwrap();
        let rows = submit(&kernel, root, "inspect", 1).await;
        let blob = package(&rows);
        let at = rows.last().unwrap().seq;
        let mut ids = vec![
            root,
            kernel.fork(root, at).await.unwrap(),
            kernel.fork(root, at).await.unwrap(),
        ];
        refs(&kernel, blob, 3).await;
        let id = ids.remove(first);
        purge(&kernel, id).await;
        while let Some(id) = ids.pop() {
            refs(&kernel, blob, (ids.len() + 1) as u64).await;
            assert_eq!(
                answers(&kernel.watch(id, None).next().await.unwrap().records),
                ["same"]
            );
            purge(&kernel, id).await;
        }
        refs(&kernel, blob, 0).await;
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_disclosure_that_changed_stops_the_driver_it_was_given_to() {
    let dir = tempfile::tempdir().unwrap();
    let ask = Asking::about("run", v2::ToolKind::Execute, &[]);
    let (drivers, agent) = peer(dir.path(), Script::answering([Prompted::Ask(vec![ask])]));
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let source = kernel.open(chat(dir.path())).await.unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("work", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
    purge(&kernel, source).await;
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    assert!(answers(&rows).is_empty());
    assert!(matches!(
        kernel.answer(gate, row.gate.revision, Answer::Accept).await,
        Err(Error::Rejected(Rejection::StaleGate))
    ));
    assert!(rows.iter().any(
        |r| matches!(r.entry,Entry::Verdict{gate:g,answer:Answer::Interrupted,..} if g==gate)
    ));
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.cancels, 1);
        assert!(matches!(
            seen.permissions.as_slice(),
            [v2::RequestPermissionOutcome::Cancelled(_)]
        ));
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_observed_answer_settles_only_while_its_sources_authorize_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut drivers, _) = peer(
        dir.path(),
        Script::answering([answer("reviewed"), answer("reviewed")]),
    );
    let held = HeldAnswer::bind(&mut drivers);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let source = kernel.open(chat(dir.path())).await.unwrap();
    for revoke in [false, true] {
        let mut open = expert(dir.path());
        open.mode.interaction = InteractionMode::Plan;
        let id = kernel.open(open).await.unwrap();
        kernel
            .submit(id, input("review", WhenBusy::Reject))
            .await
            .unwrap();
        held.wait().await;
        if revoke {
            purge(&kernel, source).await;
        }
        held.release.notify_one();
        let rows = through_turn(&mut kernel.watch(id, None), 1).await;
        if revoke {
            ended(&rows, Outcome::Cancelled);
            assert!(answers(&rows).is_empty());
            assert!(rows.iter().any(|r| matches!(
                r.entry,
                Entry::Outcome {
                    result: ToolResult::Interrupted,
                    ..
                }
            )));
        } else {
            ended(&rows, Outcome::Completed);
            assert_eq!(answers(&rows), ["reviewed"]);
        }
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_builtin_attempt_runs_on_when_a_source_elsewhere_is_withdrawn() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Echo::read());
    let model = MockModel::from_stream_turns([
        vec![children::echo("block")],
        vec![Mock::text("still here")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: host.clone(),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let source = kernel.open(chat(dir.path())).await.unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(id, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), host.entered.notified())
        .await
        .unwrap();
    purge(&kernel, source).await;
    host.release.notify_one();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    ended(&rows, Outcome::Completed);
    assert_eq!(answers(&rows), ["still here"]);
    assert!(rows.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            result: ToolResult::Ok(_),
            ..
        }
    )));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn harness_router_uses_the_session_workspace_for_a_chat_turn() {
    let dir = tempfile::tempdir().unwrap();
    let default = dir.path().canonicalize().unwrap();
    let project = default.join("project");
    std::fs::create_dir(&project).unwrap();
    let (drivers, agent) = peer(&default, Script::answering([answer("done")]));
    let kernel =
        Kernel::start(mmdb::Store::create(default.join("store")).unwrap(), drivers).unwrap();
    let id = kernel.open(expert(&project)).await.unwrap();
    submit(&kernel, id, "review", 1).await;
    let spec = kernel
        .watch(id, None)
        .next()
        .await
        .unwrap()
        .head
        .unwrap()
        .spec;
    assert_eq!(spec.cwd, project);
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.new_sessions, [project.clone()]);
        let brief: serde_json::Value = serde_json::from_str(&seen.prompts[0]).unwrap();
        assert_eq!(brief["bounds"]["cwd"], json!(project));
    }
    kernel.shutdown().await.unwrap();
}

#[test]
fn external_package_discloses_standing_orders_only_when_granted_and_never_memories() {
    let record = |seq, entry| Record {
        seq,
        turn: 1,
        at_ms: 500,
        entry,
    };
    let visible = [
        record(
            1,
            Entry::Context {
                kind: ContextKind::MemoryDelta,
                text: "private Lyon memory".into(),
            },
        ),
        record(
            2,
            Entry::Input {
                author: Author::Owner,
                receipt: ReceiptId(Uuid::now_v7()),
                parts: vec![Part::Text("review".into())],
            },
        ),
        record(
            3,
            Entry::Context {
                kind: ContextKind::Recall,
                text: "private recall".into(),
            },
        ),
    ];
    let text = "Answer in French";
    let pin = SourcePin {
        source: "orders:1".into(),
        purpose: Purpose::StandingOrders,
        content: BlobRef::of(text.as_bytes()),
    };
    for granted in [false, true] {
        let grants = if granted {
            std::slice::from_ref(&pin)
        } else {
            &[]
        };
        let disclosure = brief(
            Brief {
                goal: Goal::Owner,
                output_contract: "report",
                bounds: Bounds {
                    cwd: Path::new("/project"),
                    mode: EffectiveMode::default(),
                    forbidden: &[],
                },
                grants,
                excerpts: &[
                    Export { pin: &pin, text },
                    Export {
                        pin: &pin,
                        text: "tampered",
                    },
                ],
                max_owner_quotes: 2,
            },
            &visible,
        )
        .unwrap();
        assert_eq!(disclosure.prompt.contains(text), granted);
        assert!(!disclosure.prompt.contains("private"));
        assert!(!disclosure.prompt.contains("tampered"));
        let body: serde_json::Value = serde_json::from_str(&disclosure.prompt).unwrap();
        assert_eq!(body["goal"]["text"], json!(["review"]));
        assert_eq!(
            body["excerpts"].as_array().unwrap().len(),
            usize::from(granted)
        );
    }
}
