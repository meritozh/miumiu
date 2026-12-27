use super::*;
use crate::agents::acp::peer::{Asking, Prompted, Script};
use acp_core::schema as v2;
use external::{expert, peer};
use miumiu_contracts::harness::NativeBinding;
use miumiu_core::{
    brief::Disclosure,
    entry::{ModelItem, Outcome, ToolResult},
    permission::InteractionMode,
};
use ports::{ExternalAgent, ExternalEnd, ExternalSpec, ExternalTarget, Observed, Probe};
use tokio::{
    sync::mpsc,
    time::{advance, pause, resume, timeout, Duration},
};

pub(super) async fn preview(watch: &mut Watch) -> Draft {
    timeout(Duration::from_secs(10), async {
        loop {
            let (page, draft) = watch.next_with_drafts().await.unwrap();
            assert!(!page
                .records
                .iter()
                .any(|r| matches!(r.entry, Entry::Model { .. } | Entry::TurnEnd { .. })));
            if let Some(draft) = draft {
                return draft;
            }
        }
    })
    .await
    .expect("no draft while the peer was running")
}

fn cancelled(rows: &[Record]) {
    assert!(matches!(
        rows.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Cancelled,
            ..
        }
    ));
    assert!(!rows.iter().any(|r| matches!(r.entry, Entry::Model { .. })));
    assert!(rows.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            result: ToolResult::Interrupted,
            ..
        }
    )));
}

#[tokio::test]
async fn stopping_an_attempt_cancels_its_drivers_stop() {
    let dir = tempfile::tempdir().unwrap();
    let (drivers, agent) = peer(
        dir.path(),
        Script::answering([Prompted::UntilCancelled { chunk: "running" }]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("work", WhenBusy::Reject))
        .await
        .unwrap();
    let mut watch = kernel.watch(id, None);
    assert_eq!(preview(&mut watch).await.text, "running");
    drop(watch);
    assert_eq!(agent.seen.lock().unwrap().cancels, 0);
    kernel.stop(id).await.unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    cancelled(&rows);
    assert_eq!(agent.seen.lock().unwrap().cancels, 1);
    assert!(kernel
        .reader
        .read(|db| Ok(db.claims().next().is_none()))
        .await
        .unwrap());
    kernel.shutdown().await.unwrap();
}

/// A peer that wins the transport race and returns a valid answer after
/// seeing cancellation. Keep the real ACP driver and its native binding.
struct LateAnswer {
    driver: Arc<dyn ExternalAgent>,
    release: Arc<Notify>,
    answered: Notify,
}

#[async_trait::async_trait]
impl ExternalAgent for LateAnswer {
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
        let prompt = self
            .driver
            .prompt(spec, binding, input, events, CancellationToken::new());
        let (result, ()) = tokio::join!(prompt, async {
            stop.cancelled().await;
            self.release.notify_one();
        });
        if matches!(&result, Ok(ExternalEnd::Answered{text,..}) if text == "too late") {
            self.answered.notify_one();
        }
        result
    }
}

#[tokio::test]
async fn a_driver_outside_the_daemon_is_stopped_at_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let (mut drivers, _) = peer(
        dir.path(),
        Script::answering([Prompted::Held {
            chunk: "too late",
            release: release.clone(),
        }]),
    );
    let late = Arc::new(LateAnswer {
        driver: drivers.external.remove("peer").unwrap(),
        release,
        answered: Notify::new(),
    });
    drivers.external.insert("peer".into(), late.clone());
    let mut sub = input("review", WhenBusy::Reject);
    sub.budget.deadline_ms = Some(drivers.clock.now_ms() + 60_000);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let mut open = expert(dir.path());
    open.mode.interaction = InteractionMode::Plan;
    let id = kernel.open(open).await.unwrap();
    kernel.submit(id, sub).await.unwrap();
    assert_eq!(preview(&mut kernel.watch(id, None)).await.text, "too late");
    pause();
    advance(Duration::from_secs(61)).await;
    resume();
    timeout(Duration::from_secs(10), late.answered.notified())
        .await
        .expect("deadline did not reach the peer");
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    cancelled(&rows);
    assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_draft_reaches_the_turn_while_its_attempt_runs() {
    let dir = tempfile::tempdir().unwrap();
    let mut request = Asking::about("shell", v2::ToolKind::Execute, &[]);
    let text = |s: &str| v2::ContentBlock::Text(v2::TextContent::new(s));
    request
        .before
        .push(v2::SessionUpdate::AgentMessageChunk(v2::ContentChunk::new(
            text("half a review"),
            "review",
        )));
    request.after.push(v2::SessionUpdate::AgentMessage(
        v2::AgentMessage::new("review").content(vec![text("whole review, ")]),
    ));
    let (drivers, _) = peer(
        dir.path(),
        Script::answering([Prompted::Ask(vec![request])]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let mut watch = kernel.watch(id, None);
    let _ = watch.next_with_drafts().await.unwrap();
    kernel
        .submit(id, input("review", WhenBusy::Reject))
        .await
        .unwrap();
    let draft = preview(&mut watch).await;
    assert_eq!(
        draft,
        Draft {
            turn: 1,
            text: "half a review".into()
        }
    );
    let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
    assert_eq!(row.gate.turn, draft.turn);
    let (_, snapshot) = kernel.watch(id, None).next_with_drafts().await.unwrap();
    assert_eq!(snapshot, Some(draft));
    kernel
        .answer(gate, row.gate.revision, Answer::Accept)
        .await
        .unwrap();
    through_turn(&mut watch, 1).await;
    let (page, finished) = kernel.watch(id, None).next_with_drafts().await.unwrap();
    assert!(finished.is_none());
    let answers = page
        .records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Model { items, .. } => Some(items.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        answers,
        [vec![ModelItem::Text("whole review, asked".into())]]
    );
    assert!(matches!(
        page.records.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    kernel.shutdown().await.unwrap();
}
