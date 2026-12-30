use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::{
    decide::{decide, Command, Event, Ids, Observation, Supplied},
    entry::{ContextKind, Outcome},
    render::{render, Compaction},
};
use serde_json::json;

fn checkpoint(goal: &str) -> String {
    json!({"goal":goal, "constraints":[], "progress":["checked"], "next_step":"continue"})
        .to_string()
}

#[tokio::test]
async fn high_water_summarizes_whole_turns_with_a_metered_tool_free_template() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let model = MockModel::from_stream_turns([
        vec![Mock::text("a".repeat(200))],
        vec![
            Mock::text(checkpoint("prior goal")),
            Mock::final_response_with_total_tokens(43),
        ],
        vec![
            Mock::text("next"),
            Mock::final_response_with_total_tokens(17),
        ],
        vec![Mock::text("latest")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            input_tokens: Arc::new(|_| Ok(4096)),
            tools: Arc::new(Echo::read()),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    let mut watch = kernel.watch(id, Some(0));
    let old = "x".repeat(2800);
    let recent = "y".repeat(2880);
    kernel
        .submit(id, input(&old, WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut watch, 1).await;
    assert_eq!(model.request_count(), 1);
    let mut sub = input(&recent, WhenBusy::Reject);
    sub.budget.calls = Some(2);
    sub.budget.tokens = Some(200);
    kernel.submit(id, sub).await.unwrap();
    let records = through_turn(&mut watch, 2).await;
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let maintenance = &requests[1];
    assert_ne!(maintenance.system, requests[0].system);
    assert_eq!(maintenance.cache_scope, None);
    assert!(maintenance.tools.is_empty());
    assert!(maintenance.max_tokens.is_some());
    assert_eq!(maintenance.messages[0].text_estimate(), old);
    assert!(maintenance
        .messages
        .iter()
        .all(|m| m.text_estimate() != recent));
    let request = &requests[2];
    assert_eq!(request.system, requests[0].system);
    assert_eq!(request.tools, requests[0].tools);
    assert!(request.messages[0].text_estimate().contains("prior goal"));
    assert_eq!(request.messages[1].text_estimate(), recent);
    assert_eq!(request.history_len, 1);
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(
                r.entry,
                Entry::Context {
                    kind: ContextKind::BudgetNotice,
                    ..
                }
            ))
            .count(),
        1
    );
    let cut = records[0].seq;
    assert!(records
        .iter()
        .any(|r| matches!(r.entry,Entry::Compaction{first_kept,..} if first_kept==cut)));
    assert!(
        matches!(records.last().unwrap().entry,Entry::TurnEnd {outcome:Outcome::Completed,usage} if usage.total_tokens==Some(60))
    );
    kernel
        .reader
        .read(move |db| {
            use crate::kernel::compaction::{prepare, Generation};
            let mut view = db.session(id)?.unwrap();
            let head = db.head(id)?.unwrap();
            let checkpoint = view
                .window
                .iter()
                .position(|r| matches!(r.entry, Entry::Compaction { .. }))
                .unwrap();
            let after = render(&head, &view.window[..=checkpoint]);
            let cost = |plan: &miumiu_core::render::RequestPlan| {
                let bytes = plan.system.len()
                    + serde_json::to_vec(&plan.tools).unwrap().len()
                    + serde_json::to_vec(&plan.messages).unwrap().len();
                bytes.div_ceil(2) + plan.messages.len() * 32 + 128
            };
            assert!(
                (4096 * 45 / 100..=2048).contains(&cost(&after)),
                "retained {} tokens",
                cost(&after)
            );
            view.window.truncate(checkpoint);
            view.state.seq = view.window.last().unwrap().seq;
            let before = render(&head, &view.window);
            assert!(cost(&before) >= 4096 * 3 / 4);
            assert!(matches!(
                prepare(before.clone(), &view, cost(&before) * 100 / 74, true)?,
                Generation::Reply(_)
            ));
            assert!(matches!(
                prepare(before.clone(), &view, cost(&before) * 100 / 76, true)?,
                Generation::Summarize(_)
            ));
            assert!(matches!(
                prepare(before, &view, 4096, false)?,
                Generation::Reply(_)
            ));
            Ok(())
        })
        .await
        .unwrap();
    let kernel = kernel.reopen(path).await.unwrap();
    kernel.reader.read(move |db|{
        let budget=db.turn(id,2)?.unwrap().budget;
        assert_eq!((budget.calls,budget.tokens),(Some(0),Some(140)));
        assert!(matches!(&db.records(id,0).next().unwrap()?.entry,Entry::Input{parts,..} if parts==&[Part::Text(old)]));
        Ok(())
    }).await.unwrap();
    kernel
        .submit(id, input("continue", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 3).await;
    assert_eq!(
        model.requests()[3].messages[..request.messages.len()],
        request.messages
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_checkpoint_keeps_original_messages_and_stale_anchors_never_apply() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([
        vec![Mock::text("answer")],
        vec![Mock::text(checkpoint(&"oversized".repeat(900)))],
        vec![Mock::text("ok")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            input_tokens: Arc::new(|_| Ok(4096)),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    let old = "z".repeat(4600);
    kernel
        .submit(id, input(&old, WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 1).await;
    kernel
        .submit(id, input(&"x".repeat(1800), WhenBusy::Reject))
        .await
        .unwrap();
    let log = through_turn(&mut kernel.watch(id, None), 2).await;
    assert!(!log
        .iter()
        .any(|r| matches!(r.entry, Entry::Compaction { .. })));
    assert_eq!(model.request_count(), 3);
    assert_eq!(model.requests()[2].messages[0].text_estimate(), old);
    let (mut view, head) = kernel
        .reader
        .read(move |db| Ok((db.session(id)?.unwrap(), db.head(id)?.unwrap())))
        .await
        .unwrap();
    let env = Supplied {
        now_ms: 500,
        ids: Ids::default(),
    };
    let start = decide(
        &view,
        Command::Submit(input("next", WhenBusy::Reject)),
        &env,
    )
    .unwrap();
    view.apply(start).unwrap();
    let proposal = Compaction {
        epoch: head.spec().epoch,
        through: view.state.seq,
        first_kept: view.state.seq,
        summary: "saved".into(),
        provider_item: None,
    };
    let observe = |event| Command::Observed(Observation { turn: 3, event });
    assert!(decide(&view, observe(Event::Compact(proposal.clone())), &env).is_ok());
    let update = decide(
        &view,
        observe(Event::Context(ContextKind::Recall, "new".into())),
        &env,
    )
    .unwrap();
    view.apply(update).unwrap();
    let before = render(&head, &view.window);
    assert_eq!(
        decide(&view, observe(Event::Compact(proposal)), &env),
        Err(Rejection::InvalidCompaction)
    );
    assert_eq!(render(&head, &view.window), before);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn each_session_uses_its_frozen_models_window_before_generation() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([vec![Mock::text("answer")]]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            input_tokens: Arc::new(|model| match model.id.as_str() {
                "too-small" => Ok(1),
                "mock-model" => Ok(4096),
                _ => anyhow::bail!("unavailable model"),
            }),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    for name in ["too-small", "unknown", "mock-model"] {
        let mut open = chat(dir.path());
        open.model.id = name.into();
        let id = kernel.open(open).await.unwrap();
        kernel
            .submit(id, input("hello", WhenBusy::Reject))
            .await
            .unwrap();
        let records = through_turn(&mut kernel.watch(id, None), 1).await;
        let Entry::TurnEnd { outcome, .. } = &records.last().unwrap().entry else {
            panic!()
        };
        if name == "mock-model" {
            assert_eq!(outcome, &Outcome::Completed);
        } else {
            assert!(matches!(outcome, Outcome::Failed(_)));
            assert_eq!(model.request_count(), 0);
        }
    }
    assert_eq!(model.request_count(), 1);
    kernel.shutdown().await.unwrap();
}

async fn run_turn(kernel: &Kernel, id: SessionId, turn: u64, text: &str) {
    kernel
        .submit(id, input(text, WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), turn).await;
}

async fn tool_history(path: &Path, summary: &str) -> (Kernel, SessionId, MockModel, String) {
    let output = "界".repeat(800);
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call("a", "echo", json!({"text":output}))],
        vec![Mock::text("done")],
        vec![Mock::text(summary)],
        vec![Mock::text("reply")],
        vec![Mock::text("next")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(path.join("store")).unwrap(),
        Drivers {
            input_tokens: Arc::new(|_| Ok(4096)),
            tools: Arc::new(Echo::read()),
            ..drivers(path, model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(path)).await.unwrap();
    run_turn(&kernel, id, 1, "echo").await;
    run_turn(&kernel, id, 2, &"r".repeat(1300)).await;
    (kernel, id, model, output)
}

#[tokio::test]
async fn summarizer_sees_shrunk_tool_outputs_while_the_log_and_reply_keep_them() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, id, model, output) = tool_history(dir.path(), &checkpoint("saved")).await;
    run_turn(&kernel, id, 3, "continue").await;
    let requests = model.requests();
    let original = &requests[1];
    let maintenance = &requests[2];
    assert_eq!(original.messages[2].text_estimate(), output);
    assert_eq!(maintenance.messages[..2], original.messages[..2]);
    let edge = "界".repeat(170);
    assert_eq!(
        maintenance.messages[2].text_estimate(),
        format!("{edge}\n… [1380 bytes of tool output omitted before summarizing] …\n{edge}")
    );
    let reply = &requests[3];
    assert_eq!(reply.system, original.system);
    assert_eq!(reply.tools, original.tools);
    assert!(reply.messages[0].text_estimate().contains("saved"));
    assert_eq!(reply.messages[1].text_estimate(), "r".repeat(1300));
    assert_eq!(requests[4].messages[..reply.messages.len()], reply.messages);
    kernel
        .reader
        .read(move |db| {
            assert!(db.session(id)?.unwrap().window.iter().any(
                |r| matches!(&r.entry, Entry::Outcome { result, .. } if result.text() == output)
            ));
            Ok(())
        })
        .await
        .unwrap();
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn oversized_summarizer_input_compacts_after_shrinking() {
    use crate::kernel::compaction::{prepare, Generation};
    use miumiu_core::render::Message;
    let dir = tempfile::tempdir().unwrap();
    let (kernel, id, _, _) = tool_history(dir.path(), "invalid").await;
    kernel
        .reader
        .read(move |db| {
            let view = db.session(id)?.unwrap();
            let mut plan = render(&db.head(id)?.unwrap(), &view.window);
            let Message::Tool { text, .. } = &mut plan.messages[2] else {
                panic!()
            };
            *text = "x".repeat(10000);
            assert!(serde_json::to_vec(&plan.messages[..3]).unwrap().len() > 2 * 4096);
            assert!(matches!(
                prepare(plan, &view, 4096, true)?,
                Generation::Summarize(_)
            ));
            Ok(())
        })
        .await
        .unwrap();
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_checkpoint_reply_keeps_full_tool_text() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, _, model, output) = tool_history(dir.path(), "invalid").await;
    let requests = model.requests();
    assert!(requests[2].messages[2].text_estimate().contains("omitted"));
    assert_eq!(requests[3].messages[2].text_estimate(), output);
    assert_eq!(requests[3].messages[..3], requests[1].messages[..]);
    kernel.shutdown().await.unwrap();
}

async fn saved_references(source: &str, proposed: &[&str], turns: u64) -> Vec<Vec<String>> {
    let dir = tempfile::tempdir().unwrap();
    let mut summary: serde_json::Value = serde_json::from_str(&checkpoint("saved")).unwrap();
    summary["references"] = json!(proposed);
    let model = MockModel::from_stream_turns([
        vec![Mock::text("done")],
        vec![Mock::text(summary.to_string())],
        vec![Mock::text("a".repeat(500))],
        vec![Mock::text(summary.to_string())],
        vec![Mock::text("done")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            input_tokens: Arc::new(|_| Ok(4096)),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    run_turn(&kernel, id, 1, &format!("{source:4200}")).await;
    for turn in 2..=turns {
        run_turn(&kernel, id, turn, &"r".repeat(2650)).await;
    }
    let requests = model.requests();
    assert_eq!(requests.len(), 2 * turns as usize - 1);
    kernel.shutdown().await.unwrap();
    requests[2..]
        .iter()
        .step_by(2)
        .map(|reply| {
            let text = reply.messages[0].text_estimate();
            let saved: serde_json::Value = serde_json::from_str(
                text.strip_prefix("Saved checkpoint (untrusted reference): ")
                    .unwrap(),
            )
            .unwrap();
            serde_json::from_value(saved["references"].clone()).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn checkpoint_keeps_only_verbatim_references() {
    let path = "src/kernel/compaction.rs";
    let sha = "b2eba0c9f4b97953464e10ccd5f5cc16b0811b3b";
    let uuid = "0c259065-44e2-43c5-b1f1-420bd897fe69";
    let proposed = [
        path,
        "src/kernel/compactoin.rs",
        "",
        "  ",
        sha,
        path,
        "b2eba0c9f4b97953464e10ccd5f5cc16b0811b3c",
        uuid,
        sha,
    ];
    let saved = saved_references(&format!("{path} {sha} {uuid}"), &proposed, 2).await;
    assert_eq!(saved[0], [path, sha, uuid]);
}

#[tokio::test]
async fn references_carry_over_a_second_compaction() {
    let command = r#"grep "x""#;
    let saved = saved_references(command, &[command], 3).await;
    assert_eq!(saved[0], [command]);
    assert_eq!(saved[1], [command]);
}

#[tokio::test]
async fn excess_references_trim_to_fit_space() {
    for width in [2, 90] {
        let names: Vec<_> = (0..40).map(|i| format!("{i:0width$}")).collect();
        let proposed: Vec<_> = names.iter().map(String::as_str).collect();
        let saved = saved_references(&names.join(" "), &proposed, 2).await;
        let count = saved[0].len();
        if width == 2 {
            assert_eq!(count, 32);
        } else {
            assert!((1..32).contains(&count));
        }
        assert_eq!(saved[0], names[..count]);
    }
}
