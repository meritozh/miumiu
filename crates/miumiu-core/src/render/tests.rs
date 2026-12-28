use super::*;
use proptest::{
    collection::vec,
    prelude::*,
    test_runner::{Config, RngSeed, TestRunner},
};
use uuid::Uuid;

fn input(text: &str) -> Entry {
    Entry::Input {
        receipt: ReceiptId(Uuid::from_u128(1)),
        author: Author::Owner,
        parts: vec![Part::Text(text.into())],
    }
}

fn model(items: Vec<ModelItem>) -> Entry {
    Entry::Model {
        step: 1,
        id: None,
        items,
        usage: Usage::default(),
    }
}

fn record(seq: Seq, turn: Turn, entry: Entry) -> Record {
    Record {
        seq,
        turn,
        at_ms: seq,
        entry,
    }
}

fn extension(kind: u8, n: u64, text: String) -> Entry {
    let call = CallId(Uuid::from_u128(n.into()));
    match kind {
        0 => input(&text),
        1 => Entry::Context {
            kind: ContextKind::Time,
            text,
        },
        2 => model(vec![ModelItem::Text(text)]),
        3 => model(vec![ModelItem::ToolCall {
            call,
            id: "item".into(),
            call_id: Some(n.to_string()),
            name: "read".into(),
            arguments: serde_json::json!({"value":text}),
        }]),
        4 => Entry::Outcome {
            call,
            attempt: 1,
            result: ToolResult::Ok(ToolOutput::capture(text).0),
        },
        5 => Entry::Gate {
            gate: GateId(call.0),
            ask: Ask::Question { text },
        },
        6 => Entry::Context {
            kind: ContextKind::BudgetNotice,
            text,
        },
        7 => Entry::TurnEnd {
            outcome: Outcome::Completed,
            usage: Usage::default(),
        },
        8 => Entry::Outcome {
            call,
            attempt: 1,
            result: ToolResult::EffectUnknown,
        },
        _ => Entry::Verdict {
            gate: GateId(call.0),
            answer: Answer::Text(text),
            by: Actor::Owner,
        },
    }
}

#[test]
fn m1_serialized_plans_are_pure_and_append_only_across_turns() {
    let mut runner = TestRunner::new(Config {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x51_2026_1228),
        failure_persistence: None,
        ..Config::default()
    });
    let head = test_head();
    let sequences = vec((0u8..10, ".{0,32}"), 1..32);
    runner
        .run(&sequences, |steps| {
            let mut log = vec![record(1, 1, input("begin"))];
            let mut turn = 1;

            let mut boundary = 0;
            // Always cross at least one turn, even in the smallest shrunk case.
            for (kind, text) in steps
                .into_iter()
                .chain([(7, String::new()), (0, "next".into())])
            {
                let before = render(&head, &log);
                let bytes = serde_json::to_vec(&before).unwrap();

                let marker = format!("],\"history_len\":{}}}", before.history_len);
                let prefix = bytes.strip_suffix(marker.as_bytes()).unwrap();
                let seq = log.len() as u64 + 1;
                log.push(record(seq, turn, extension(kind, seq, text)));
                let plan = render(&head, &log);
                let bytes = serde_json::to_vec(&plan).unwrap();
                let reloaded: Vec<Record> =
                    serde_json::from_slice(&serde_json::to_vec(&log).unwrap()).unwrap();
                prop_assert_eq!(
                    &bytes,
                    &serde_json::to_vec(&render(&head, &reloaded)).unwrap(),
                    "R2"
                );
                prop_assert!(bytes.starts_with(prefix), "R1 after extension");
                if kind == 7 {
                    turn += 1;
                    boundary = plan.messages.len();
                } else if kind != 5 {
                    prop_assert_eq!(plan.history_len, boundary);
                }
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn m3_fork_matches_parent_golden_before_diverging() {
    let head = test_head();
    let fork = head.fork(SessionId(Uuid::from_u128(2)), 2);
    let log = [
        record(1, 1, input("one")),
        record(2, 1, model(vec![ModelItem::Text("two".into())])),
    ];
    let parent = render(&head, &log);
    let bytes = serde_json::to_vec(&parent).unwrap();
    assert_eq!(bytes, serde_json::to_vec(&render(&fork, &log)).unwrap());
    assert_eq!(
        std::str::from_utf8(&bytes).unwrap(),
        include_str!("fork.json").trim_end()
    );
    let mut child = log.to_vec();
    child.push(record(3, 2, input("three")));
    let next = render(&fork, &child);
    assert!(next.messages.starts_with(&parent.messages));
    assert_eq!(next.history_len, 2);
}

#[test]
fn compaction_replaces_only_the_prefix_and_history_includes_the_summary() {
    let head = test_head();
    let item = Some(BlobRef::of(b"opaque"));
    let log = [
        record(1, 1, input(&"old".repeat(200))),
        record(2, 2, input("keep")),
        record(
            3,
            2,
            Entry::Compaction {
                epoch: 1,
                summary: "short".into(),
                first_kept: 2,
                provider_item: item,
            },
        ),
        record(4, 2, input("steer")),
    ];
    let plan = render(&head, &log);
    assert_eq!(plan.system, head.system());
    assert_eq!(plan.history_len, 1);
    assert_eq!(
        plan.messages,
        [
            Message::Summary {
                text: "short".into(),
                provider_item: item
            },
            message(&input("keep"), head.spec()).unwrap(),
            message(&input("steer"), head.spec()).unwrap(),
        ]
    );
    let next = head
        .advance(head.spec().model.clone(), 4, "new".into(), vec![], None)
        .unwrap();
    let cold = render(&next, &log);
    assert_ne!(cold.cache_scope, plan.cache_scope);
    assert_eq!(
        cold.messages,
        [message(&input("steer"), next.spec()).unwrap()]
    );
}

#[test]
fn media_and_opaque_reasoning_replay_verbatim_and_uncertainty_is_explicit() {
    let blob = BlobRef::of(b"normalized");
    let media = Part::Media {
        mime: "image/png".into(),
        blob,
    };
    let reasoning = ModelItem::Reasoning {
        kind: Some(ReasoningKind::OpenAiResponses),
        id: Some("r".into()),
        summary: vec!["summary".into()],
        text: None,
        signature: None,
        encrypted: Some("++/abc=".into()),
    };
    let log = [
        record(
            1,
            1,
            Entry::Input {
                receipt: ReceiptId(Uuid::from_u128(1)),
                author: Author::Owner,
                parts: vec![media.clone()],
            },
        ),
        record(2, 1, model(vec![reasoning.clone()])),
        record(3, 1, extension(8, 3, String::new())),
    ];
    let plan = render(&test_head(), &log);
    assert_eq!(
        plan.messages[0],
        Message::Input {
            author: Author::Owner,
            parts: vec![media]
        }
    );
    assert_eq!(
        plan.messages[1],
        Message::Assistant {
            id: None,
            items: vec![reasoning]
        }
    );
    assert!(
        matches!(&plan.messages[2], Message::Tool { is_error:true,text,.. } if text.contains("Do not retry"))
    );
}

#[test]
fn a_stale_nonshrinking_or_split_turn_summary_leaves_the_window_intact() {
    let head = test_head();
    let log = [
        record(1, 1, input(&"old".repeat(300))),
        record(2, 2, input("keep")),
        record(3, 2, input("steer")),
    ];
    let candidate = Compaction {
        epoch: 1,
        through: 3,
        first_kept: 2,
        summary: "short".into(),
        provider_item: None,
    };
    assert!(candidate.clone().checked(head.spec(), &log).is_some());
    for bad in [
        Compaction {
            through: 2,
            ..candidate.clone()
        },
        Compaction {
            epoch: 2,
            ..candidate.clone()
        },
        Compaction {
            summary: "long".repeat(512),
            ..candidate.clone()
        },
        Compaction {
            first_kept: 3,
            ..candidate
        },
    ] {
        assert!(bad.checked(head.spec(), &log).is_none());
    }
}

#[test]
fn revoking_a_prefix_also_revokes_its_later_summary_and_opaque_item() {
    let head = test_head();
    let mut log = vec![
        record(1, 1, input(&"private".repeat(200))),
        record(2, 2, input("retained")),
    ];
    let summary = Compaction {
        epoch: 1,
        through: 2,
        first_kept: 2,
        summary: "private".into(),
        provider_item: Some(BlobRef::of(b"private")),
    }
    .checked(head.spec(), &log)
    .unwrap();
    log.push(record(3, 2, summary));
    let cold = head
        .advance(head.spec().model.clone(), 2, "new".into(), vec![], None)
        .unwrap();
    let plan = render(&cold, &log);
    assert_eq!(
        plan.messages,
        [Message::Input {
            author: Author::Owner,
            parts: vec![Part::Text("retained".into())]
        }]
    );
    assert_eq!(plan.history_len, 0);
}

#[test]
fn memory_delta_projects_only_framed_lines_to_a_disclosed_head() {
    use crate::alignment::CARD_HEADER;
    let head = test_head();
    let text = MemoryDelta::encode(913, vec!["first\nline".into()]);
    assert_eq!(MemoryDelta::decode(&text).unwrap().through(), 913);
    let log = [record(
        1,
        1,
        Entry::Context {
            kind: ContextKind::MemoryDelta,
            text,
        },
    )];
    assert_eq!(
        render(&head, &log).messages,
        [Message::Context {
            kind: ContextKind::MemoryDelta,
            text: format!("{CARD_HEADER}\nfirst line"),
        }]
    );
    let mut spec = head.spec().clone();
    spec.disclose_memory = false;
    let restricted = SessionHead::freeze(spec, String::new(), vec![], None).unwrap();
    assert!(render(&restricted, &log).messages.is_empty());
}
