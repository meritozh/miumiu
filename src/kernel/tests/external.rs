use super::*;
use crate::agents::acp::{
    peer::{Asking, Prompted, Script, ScriptedConnector},
    AcpDriver,
};
use acp_core::schema as v2;
use miumiu_core::entry::{ExternalUpdate, Outcome, ToolResult};
use plugin_config::{AcpModes, CustomAgent};
use tokio::time::{timeout, Duration};

fn peer(cwd: &Path, script: Script) -> (Drivers, ScriptedConnector) {
    let agent = ScriptedConnector::new(script);
    let driver = AcpDriver::new(
        "peer".into(),
        CustomAgent {
            command: "scripted".into(),
            args: vec![],
            env: vec![],
            model: None,
            modes: AcpModes {
                plan: Some("plan".into()),
                approval_required: Some("default".into()),
                full_access: Some("auto".into()),
                ..Default::default()
            },
        },
        Box::new(agent.clone()),
        crate::tools::sandbox::Sandbox::new(cwd.to_owned(), Default::default()).unwrap(),
    );
    let mut drivers = drivers(cwd, MockModel::default());
    drivers.external.insert("peer".into(), Arc::new(driver));
    (drivers, agent)
}

fn expert(cwd: &Path) -> OpenSession {
    let mut open = control::required(cwd);
    open.agent = AgentRef::External {
        profile: "peer".into(),
    };
    open.owner_card = Some("private wake".into());
    open
}

fn answer(text: &'static str) -> Prompted {
    Prompted::Answer {
        chunks: vec![text],
        stop: v2::StopReason::EndTurn,
    }
}

#[tokio::test]
async fn a_keyed_brief_and_the_insertion_survive_reopen_without_resending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, agent) = peer(dir.path(), Script::answering([answer("reviewed")]));
    let kernel = Kernel::start(mmdb::Store::create(&path).unwrap(), drivers).unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let request = input("review this", WhenBusy::Reject);
    let receipt = kernel.submit(id, request.clone()).await.unwrap();
    through_turn(&mut kernel.watch(id, None), 1).await;
    let kernel = kernel.reopen(path).await.unwrap();
    assert_eq!(kernel.submit(id, request).await.unwrap(), receipt);
    let page = kernel.watch(id, None).next().await.unwrap();
    let entries = page.records;
    assert!(
        matches!(
            entries.last().unwrap().entry,
            Entry::TurnEnd {
                outcome: Outcome::Completed,
                ..
            }
        ),
        "{entries:?}"
    );
    let Entry::Intent(intent) = &entries[1].entry else {
        panic!()
    };
    let Entry::ExternalPrompt {
        package,
        through: 1,
        ..
    } = entries[2].entry
    else {
        panic!()
    };
    assert_eq!(intent.policy.target, "session-1");
    assert!(
        matches!(&entries[3].entry, Entry::External {update:ExternalUpdate::Accepted {message_id},..} if !message_id.is_empty())
    );
    let bytes = kernel
        .reader
        .read(move |db| Ok(db.blob(package)?.unwrap()))
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["goal"]["text"], serde_json::json!(["review this"]));
    assert!(bytes.len() <= miumiu_core::brief::MAX_BYTES);
    assert_eq!(intent.policy.args_digest, package.0);
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.prompts, [String::from_utf8(bytes).unwrap()]);
        assert!(!seen.prompts[0].contains("private wake"));
        assert_eq!(seen.keys, [Some(intent.key.unwrap().0.to_string())]);
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn losing_the_insertion_commit_never_replays_a_writable_prompt() {
    for after_write in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let (drivers, agent) = peer(dir.path(), Script::answering([answer("answer")]));
        let fault = FaultStore {
            inner: mmdb::Store::create(&path).unwrap(),
            fail: Box::new(|changes| {
                changes.iter().flat_map(|c| &c.entries).any(|r| {
                    matches!(
                        r.entry,
                        Entry::External {
                            update: ExternalUpdate::Accepted { .. },
                            ..
                        }
                    )
                })
            }),
            after_write,
        };
        let kernel = Kernel::start(fault, drivers).unwrap();
        let id = kernel.open(expert(dir.path())).await.unwrap();
        let request = input("write", WhenBusy::Reject);
        let receipt = kernel.submit(id, request.clone()).await.unwrap();
        timeout(Duration::from_secs(10), kernel.supervisor.root.cancelled())
            .await
            .unwrap();
        let kernel = kernel.reopen(path).await.unwrap();
        assert_eq!(kernel.submit(id, request).await.unwrap(), receipt);
        let rows = kernel.watch(id, None).next().await.unwrap().records;
        assert_eq!(
            rows.iter().any(|r| matches!(
                r.entry,
                Entry::External {
                    update: ExternalUpdate::Accepted { .. },
                    ..
                }
            )),
            after_write
        );
        assert!(rows.iter().any(|r| matches!(
            r.entry,
            Entry::Outcome {
                result: ToolResult::EffectUnknown,
                ..
            }
        )));
        assert_eq!(kernel.inbox(None).next().await.unwrap().gates.len(), 1);
        assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn external_requests_need_a_live_verdict_and_widening_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let ask = Asking::about("shell", v2::ToolKind::Execute, &[]);
    let (drivers, agent) = peer(
        dir.path(),
        Script::answering([Prompted::Ask(vec![ask]), Prompted::Widen("auto")]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let mut inbox = kernel.inbox(None);
    kernel
        .submit(id, input("inspect", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = control::approval(&mut inbox).await;
    assert!(agent.seen.lock().unwrap().permissions.is_empty());
    kernel
        .answer(gate, row.gate.revision, Answer::AcceptForSession)
        .await
        .unwrap();
    let mut watch = kernel.watch(id, None);
    through_turn(&mut watch, 1).await;
    assert!(matches!(&agent.seen.lock().unwrap().permissions[..],
        [v2::RequestPermissionOutcome::Selected(s)] if s.option_id.to_string() == "option-1"));
    kernel
        .submit(id, input("more", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut watch, 2).await;
    assert!(rows.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            result: ToolResult::EffectUnknown,
            ..
        }
    )));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn purge_revokes_live_disclosure_and_forbids_answer_publication() {
    let dir = tempfile::tempdir().unwrap();
    let (drivers, agent) = peer(
        dir.path(),
        Script::answering([Prompted::UntilCancelled { chunk: "draft" }]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let source = kernel.open(chat(dir.path())).await.unwrap();
    let preview = kernel.purge(source, None).await.unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let mut watch = kernel.watch(id, None);
    kernel
        .submit(id, input("work", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if watch.next().await.unwrap().records.iter().any(|r| {
                matches!(
                    r.entry,
                    Entry::External {
                        update: ExternalUpdate::Accepted { .. },
                        ..
                    }
                )
            }) {
                break;
            }
        }
    })
    .await
    .unwrap();
    kernel.purge(source, Some(preview.digest)).await.unwrap();
    let rows = through_turn(&mut watch, 1).await;
    assert!(!rows.iter().any(|r| matches!(r.entry, Entry::Model { .. })));
    assert_eq!(agent.seen.lock().unwrap().cancels, 1);
    kernel.shutdown().await.unwrap();
}
