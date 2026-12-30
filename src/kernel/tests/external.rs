use super::*;
use crate::agents::acp::{
    peer::{Asking, Prompted, Script, ScriptedConnector},
    AcpDriver,
};
use acp_core::schema as v2;
use miumiu_core::{
    entry::{ExternalUpdate, Outcome, ToolResult},
    AgentOption, AgentOptionCategory,
};
use plugin_config::{AcpModes, CustomAgent};
use tokio::time::{timeout, Duration};

pub(super) fn peer(cwd: &Path, script: Script) -> (Drivers, ScriptedConnector) {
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

pub(super) fn expert(cwd: &Path) -> OpenSession {
    let mut open = control::required(cwd);
    open.agent = AgentRef::External {
        profile: "peer".into(),
    };
    open.disclose_memory = true;
    open
}

async fn private_fact(kernel: &Kernel) {
    use miumiu_core::alignment::{FactClass, Scope};
    kernel.remember(Uuid::now_v7(), FactClass::Personal, Scope::Global, "private wake".into()).await.unwrap();
}

pub(super) fn answer(text: &'static str) -> Prompted {
    Prompted::Answer {
        chunks: vec![text],
        stop: v2::StopReason::EndTurn,
    }
}

#[tokio::test]
async fn an_agent_option_survives_restart_and_is_invalid_on_builtin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, agent) = peer(dir.path(), Script::answering([]));
    let kernel = Kernel::start(mmdb::Store::create(&path).unwrap(), drivers).unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let builtin = kernel.open(chat(dir.path())).await.unwrap();
    let choice = AgentOptionValue::Choice("fast".into());
    assert!(matches!(
        kernel
            .set_agent_option(builtin, "model".into(), Some(choice.clone()))
            .await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    kernel
        .set_agent_option(id, "model".into(), Some(choice.clone()))
        .await
        .unwrap();
    let kernel = kernel.reopen(path).await.unwrap();
    let summary = kernel.head(id).await.unwrap();
    assert_eq!(summary.agent_options["model"], choice);
    assert_eq!(summary.through, 0);
    kernel
        .set_agent_option(id, "model".into(), None)
        .await
        .unwrap();
    assert!(kernel.head(id).await.unwrap().agent_options.is_empty());
    assert!(agent.seen.lock().unwrap().new_sessions.is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_keyed_brief_and_the_insertion_survive_reopen_without_resending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, agent) = peer(dir.path(), Script::answering([answer("reviewed")]));
    let kernel = Kernel::start(mmdb::Store::create(&path).unwrap(), drivers).unwrap();
    private_fact(&kernel).await;
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let head = kernel.head(id).await.unwrap().head;
    assert!(!head.spec.disclose_memory && head.owner_card.is_none());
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
    let mut ask = Asking::about("shell", v2::ToolKind::Execute, &[]);
    ask.request = v2::CommandPermissionSubject::new("ls", dir.path().to_owned()).into();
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

#[tokio::test]
async fn an_external_child_sends_only_the_committed_source_pinned_brief() {
    use crate::llm::providers::mock::MockStreamEvent as Mock;
    let dir = tempfile::tempdir().unwrap();
    let (mut drivers, agent) = peer(dir.path(), Script::answering([answer("result")]));
    let delegate = |task| {
        Mock::tool_call(
            "child",
            "delegate",
            serde_json::json!({"task":task,"harness":"peer","plan":true}),
        )
    };
    drivers.tools = Arc::new(children::Family::default());
    drivers.model = Arc::new(MockModel::from_stream_turns([
        vec![delegate("private wake")],
        vec![Mock::text("refused")],
        vec![delegate("review")],
        vec![Mock::text("done")],
    ]));
    let store = FaultStore {
        inner: mmdb::Store::create(dir.path().join("store")).unwrap(),
        fail: Box::new(|changes| {
            if changes
                .iter()
                .flat_map(|c| &c.entries)
                .any(|r| matches!(r.entry, Entry::ChildEnd { .. }))
            {
                assert!(matches!(
                    changes[0].entries.last().unwrap().entry,
                    Entry::TurnEnd {
                        outcome: Outcome::Completed,
                        ..
                    }
                ));
                assert!(matches!(
                    changes[1].entries[0].entry,
                    Entry::ChildEnd { .. }
                ));
            }
            false
        }),
        after_write: false,
    };
    let kernel = Kernel::start(store, drivers).unwrap();
    private_fact(&kernel).await;
    let mut open = control::required(dir.path());
    open.system.push_str("workspace-marker");
    open.agents_files.push(AgentsFile {
        path: "AGENTS.md".into(),
        state: miumiu_core::session::AgentsFileState::Loaded,
    });
    open.disclose_memory = true;
    let id = kernel.open(open).await.unwrap();
    let mut watch = kernel.watch(id, None);
    kernel
        .submit(id, input("review", WhenBusy::Reject))
        .await
        .unwrap();
    let denied = through_turn(&mut watch, 1).await;
    assert!(!denied
        .iter()
        .any(|r| matches!(r.entry, Entry::Child { .. })));
    assert!(agent.seen.lock().unwrap().prompts.is_empty());
    kernel
        .submit(id, input("review", WhenBusy::Reject))
        .await
        .unwrap();
    let records = through_turn(&mut watch, 2).await;
    let (child, blob) = records
        .iter()
        .find_map(|r| match r.entry {
            Entry::Child { session, brief, .. } => Some((session, brief)),
            _ => None,
        })
        .unwrap();
    let prompt = kernel
        .reader
        .read(move |db| {
            assert_eq!(db.blob_refcount(blob)?, 2);
            Ok(db.blob(blob)?.unwrap())
        })
        .await
        .unwrap();
    let text = String::from_utf8(prompt).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["goal"]["text"], "review");
    assert_eq!(value["goal"]["pin"]["purpose"], "Task");
    assert!(!text.contains("private wake"));
    assert!(!text.contains("workspace-marker"));
    assert_eq!(agent.seen.lock().unwrap().prompts, [text]);
    assert!(records.iter().any(|r|matches!(&r.entry,Entry::ChildEnd {summary,..} if summary=="Unverified external report\nresult")));
    let page = kernel.watch(child, None).next().await.unwrap();
    assert!(page.head.unwrap().spec.agents_files.is_empty());
    assert!(page
        .records
        .iter()
        .any(|r| matches!(r.entry, Entry::ExternalPrompt {package,..} if package==blob)));
    let report = kernel.purge(id, None).await.unwrap();
    kernel.purge(id, Some(report.digest)).await.unwrap();
    assert_eq!(
        kernel
            .reader
            .read(move |db| Ok(db.blob_refcount(blob)?))
            .await
            .unwrap(),
        0
    );
    kernel.shutdown().await.unwrap();
}

fn recorded_options(records: &[Record]) -> &[AgentOption] {
    let mut updates = records.iter().filter_map(|r| match &r.entry {
        Entry::External {
            update: ExternalUpdate::ConfigOptions { options },
            ..
        } => Some(options),
        _ => None,
    });
    let options = updates.next().expect("confirmed options for this turn");
    assert!(updates.next().is_none());
    options
}

#[tokio::test]
async fn an_agent_option_applies_next_turn_without_breaking_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let script = Script {
        options: vec![v2::SessionConfigOption::boolean(
            "ultracode",
            "Ultracode",
            false,
        )],
        ..Script::answering([answer("first"), answer("second")])
    };
    let (drivers, agent) = peer(dir.path(), script);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    let mut watch = kernel.watch(id, None);
    kernel
        .submit(id, input("start", WhenBusy::Reject))
        .await
        .unwrap();
    let first = through_turn(&mut watch, 1).await;
    kernel
        .set_agent_option(id, "ultracode".into(), Some(AgentOptionValue::Toggle(true)))
        .await
        .unwrap();
    kernel
        .submit(id, input("continue", WhenBusy::Reject))
        .await
        .unwrap();
    let second = through_turn(&mut watch, 2).await;
    for (records, enabled) in [(&first, false), (&second, true)] {
        assert_eq!(
            recorded_options(records),
            [AgentOption {
                id: "ultracode".into(),
                name: "Ultracode".into(),
                category: AgentOptionCategory::Other,
                value: AgentOptionValue::Toggle(enabled),
                choices: vec![],
            }]
        );
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnd {
                outcome: Outcome::Completed,
                ..
            }
        ));
    }
    assert_eq!(kernel.sessions().await.unwrap().len(), 1);
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.loaded, ["session-1"]);
        assert_eq!(seen.new_sessions.len(), 1);
        assert_eq!(seen.options_set, [("ultracode".into(), "true".into())]);
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn confirmed_options_flatten_groups_and_bound_agent_supplied_text() {
    use miumiu_core::{MAX_CHOICES, MAX_OPTIONS, MAX_OPTION_ID, MAX_OPTION_TEXT};
    let dir = tempfile::tempdir().unwrap();
    let long = "界".repeat(MAX_OPTION_TEXT);
    let choices = (1..=MAX_CHOICES)
        .map(|i| v2::SessionConfigSelectOption::new(i.to_string(), long.clone()))
        .collect::<Vec<_>>();
    let groups = vec![
        v2::SessionConfigSelectGroup::new(
            "a",
            "A",
            vec![v2::SessionConfigSelectOption::new("0", "Zero")],
        ),
        v2::SessionConfigSelectGroup::new("b", "B", choices),
    ];
    let mut script = Script::answering([answer("done")]);
    script.options = vec![
        v2::SessionConfigOption::boolean("x".repeat(MAX_OPTION_ID + 1), "Invalid", true),
        v2::SessionConfigOption::select("effort", long, "1", groups)
            .category(v2::SessionConfigOptionCategory::ThoughtLevel),
    ];
    script.options.extend(
        (0..MAX_OPTIONS)
            .map(|i| v2::SessionConfigOption::boolean(format!("flag-{i}"), "Flag", true)),
    );
    let (drivers, _) = peer(dir.path(), script);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("inspect", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    let options = recorded_options(&rows);
    assert_eq!(options.len(), MAX_OPTIONS);
    let effort = &options[0];
    assert_eq!(effort.category, AgentOptionCategory::ThoughtLevel);
    assert_eq!(effort.value, AgentOptionValue::Choice("1".into()));
    assert_eq!(effort.choices.len(), MAX_CHOICES);
    assert_eq!(effort.choices[0].value, "0");
    assert_eq!(effort.choices[1].value, "1");
    assert_eq!(effort.name, "界".repeat(MAX_OPTION_TEXT / "界".len()));
    assert_eq!(effort.choices[1].name, effort.name);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_after_reopen_sends_only_owner_delta_and_never_crosses_a_fork_or_purge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let mut script = Script::answering([
        answer("first answer"),
        answer("second answer"),
        answer("fork answer"),
        answer("new epoch"),
    ]);
    script.replay = vec!["remote replay"];
    let (drivers, agent) = peer(dir.path(), script);
    let kernel = Kernel::start(mmdb::Store::create(&path).unwrap(), drivers).unwrap();
    let mut spec = expert(dir.path());
    spec.mode.interaction = miumiu_core::permission::InteractionMode::Plan;
    let id = kernel.open(spec).await.unwrap();
    kernel
        .submit(id, input("initial task", WhenBusy::Reject))
        .await
        .unwrap();
    let initial = through_turn(&mut kernel.watch(id, None), 1).await;
    let at = initial.last().unwrap().seq;
    let kernel = kernel.reopen(path).await.unwrap();
    kernel
        .submit(id, input("delta only", WhenBusy::Reject))
        .await
        .unwrap();
    let continued = through_turn(&mut kernel.watch(id, Some(at)), 2).await;
    assert!(!format!("{continued:?}").contains("remote replay"));
    let fork = kernel.fork(id, at).await.unwrap();
    kernel
        .submit(fork, input("fork task", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(fork, Some(at)), 2).await;
    let preview = kernel.purge(fork, None).await.unwrap();
    kernel.purge(fork, Some(preview.digest)).await.unwrap();
    kernel
        .submit(id, input("fresh", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 3).await;
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.loaded, ["session-1"]);
        assert_eq!(seen.mcp_counts, [0, 0, 0, 0]);
        assert_eq!(seen.new_sessions.len(), 3);
        let prompts: Vec<serde_json::Value> = seen
            .prompts
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(prompts.len(), 4);
        assert_eq!(
            prompts[1],
            serde_json::json!([{"seq":at+1,"text":["delta only"]}])
        );
        assert_eq!(prompts[2]["goal"]["text"], serde_json::json!(["fork task"]));
        assert_eq!(prompts[3]["goal"]["text"], serde_json::json!(["fresh"]));
        assert_ne!(seen.keys[0], seen.keys[1]);
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_refused_resume_opens_only_for_an_explicit_self_contained_new_task() {
    for independent in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut script = Script::answering([answer("previous"), answer("new")]);
        script.refuses_load = true;
        let (drivers, agent) = peer(dir.path(), script);
        let kernel = Kernel::start(
            mmdb::Store::create(dir.path().join("store")).unwrap(),
            drivers,
        )
        .unwrap();
        let id = kernel.open(expert(dir.path())).await.unwrap();
        let mut watch = kernel.watch(id, None);
        kernel
            .submit(id, input("first", WhenBusy::Reject))
            .await
            .unwrap();
        through_turn(&mut watch, 1).await;
        let mut request = input("new task", WhenBusy::Reject);
        request.self_contained = independent;
        kernel.submit(id, request.clone()).await.unwrap();
        let second = through_turn(&mut watch, 2).await;
        request.self_contained = !independent;
        assert!(matches!(
            kernel.submit(id, request).await,
            Err(Error::Rejected(Rejection::Conflict))
        ));
        {
            let seen = agent.seen.lock().unwrap();
            assert_eq!(seen.loaded, ["session-1"]);
            assert_eq!(seen.new_sessions.len(), 1 + usize::from(independent));
            assert_eq!(seen.prompts.len(), seen.new_sessions.len());
            if independent {
                let prompt: serde_json::Value = serde_json::from_str(&seen.prompts[1]).unwrap();
                assert_eq!(prompt["goal"]["text"], serde_json::json!(["new task"]));
                assert!(!seen.prompts[1].contains("first"));
                assert!(matches!(
                    second.last().unwrap().entry,
                    Entry::TurnEnd {
                        outcome: Outcome::Completed,
                        ..
                    }
                ));
            } else {
                assert!(!second.iter().any(|r| matches!(r.entry, Entry::Intent(_))));
                assert!(matches!(
                    second.last().unwrap().entry,
                    Entry::TurnEnd {
                        outcome: Outcome::Failed(_),
                        ..
                    }
                ));
            }
        }
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_narrower_mode_changes_the_external_brief_and_breaks_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let (drivers, agent) = peer(
        dir.path(),
        Script::answering([answer("one"), answer("two")]),
    );
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let open = expert(dir.path());
    let mut plan = open.mode;
    plan.interaction = miumiu_core::permission::InteractionMode::Plan;
    let id = kernel.open(open).await.unwrap();
    kernel
        .submit(id, input("one", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 1).await;
    kernel.change_mode(id, ask_mode(plan)).await.unwrap();
    kernel
        .submit(id, input("two", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 2).await;
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.new_sessions.len(), 2);
        assert!(seen.loaded.is_empty());
        assert!(seen.prompts[1].contains("plan"));
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn external_decline_delivers_only_reject_once() {
    let dir = tempfile::tempdir().unwrap();
    let ask = Asking::about("shell", v2::ToolKind::Execute, &[]);
    let (drivers, agent) = peer(dir.path(), Script::answering([Prompted::Ask(vec![ask])]));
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
        .answer(
            gate,
            row.gate.revision,
            Answer::DeclineWithReason("private correction".into()),
        )
        .await
        .unwrap();
    let mut watch = kernel.watch(id, None);
    through_turn(&mut watch, 1).await;
    assert!(matches!(&agent.seen.lock().unwrap().permissions[..],
        [v2::RequestPermissionOutcome::Selected(s)] if s.option_id.to_string() == "option-2"));
    kernel.shutdown().await.unwrap();
}
