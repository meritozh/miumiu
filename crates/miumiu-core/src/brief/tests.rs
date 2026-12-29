use super::*;
use crate::{
    entry::{ContextKind, ModelItem, Usage},
    session::ReceiptId,
};
use uuid::Uuid;

fn record(seq: Seq, entry: Entry) -> Record {
    Record {
        seq,
        turn: 1,
        at_ms: 1,
        entry,
    }
}

fn input(seq: Seq, text: &str) -> Record {
    record(
        seq,
        Entry::Input {
            receipt: ReceiptId(Uuid::from_u128(seq.into())),
            author: Author::Owner,
            parts: vec![Part::Text(text.into())],
        },
    )
}

fn spec<'a>() -> Brief<'a> {
    Brief {
        goal: Goal::Owner,
        output_contract: "summary",
        bounds: Bounds {
            cwd: Path::new("/project"),
            mode: EffectiveMode::default(),
            forbidden: &[],
        },
        grants: &[],
        excerpts: &[],
        max_owner_quotes: 0,
    }
}

#[test]
fn external_package_discloses_standing_orders_only_when_granted_and_never_memories() {
    let pin = SourcePin {
        source: "order-1".into(),
        purpose: Purpose::StandingOrders,
        content: BlobRef::of(b"granted"),
    };
    let log = [
        input(1, "older"),
        input(2, "previous"),
        record(
            3,
            Entry::Context {
                kind: ContextKind::MemoryDelta,
                text: "private".into(),
            },
        ),
        input(4, "goal"),
    ];
    let excerpts = [
        Export {
            pin: &pin,
            text: "granted",
        },
        Export {
            pin: &pin,
            text: "substitution",
        },
    ];
    let ungranted = brief(
        Brief {
            excerpts: &excerpts,
            ..spec()
        },
        &log,
    )
    .unwrap();
    for excluded in ["private", "previous", "granted", "substitution"] {
        assert!(!ungranted.prompt.contains(excluded));
    }
    let grants = [pin.clone()];
    let granted = brief(
        Brief {
            grants: &grants,
            excerpts: &excerpts,
            max_owner_quotes: 1,
            ..spec()
        },
        &log,
    )
    .unwrap();
    for included in [
        "goal", "previous", "granted", "order-1", "/project", "summary",
    ] {
        assert!(granted.prompt.contains(included));
    }
    for excluded in ["private", "older", "substitution"] {
        assert!(!granted.prompt.contains(excluded));
    }
    assert_eq!(granted.through, 4);
    assert_eq!(
        brief(
            Brief {
                goal: Goal::Delegated(excerpts[0]),
                grants: &grants,
                ..spec()
            },
            &log
        ),
        Err(DisclosureError::Unauthorized)
    );
}

#[test]
fn resume_contains_only_new_owner_text() {
    let log = [
        input(1, "old"),
        record(
            2,
            Entry::Model {
                step: 1,
                id: None,
                items: vec![ModelItem::Text("private".into())],
                usage: Usage::default(),
            },
        ),
        record(
            3,
            Entry::Input {
                receipt: ReceiptId(Uuid::from_u128(1)),
                author: Author::Quote,
                parts: vec![Part::Text("quote".into())],
            },
        ),
        input(4, "new"),
        input(5, "latest"),
    ];
    let next = delta(&log, 1).unwrap();
    assert_eq!(
        next.prompt,
        r#"[{"seq":4,"text":["new"]},{"seq":5,"text":["latest"]}]"#
    );
    assert_eq!(
        delta(&log, next.through),
        Err(DisclosureError::MissingInput)
    );
}

#[test]
fn budget_counts_escaped_utf8_and_never_truncates_required_text() {
    let large = "漢\"".repeat(1000);
    let log = [input(1, &large), input(2, "ok")];
    let package = brief(
        Brief {
            max_owner_quotes: 10,
            ..spec()
        },
        &log,
    )
    .unwrap();
    assert!(package.prompt.len().div_ceil(2) + 128 + 32 <= MAX_TOKENS);
    assert!(!package.prompt.contains('漢'));
    assert_eq!(brief(spec(), &log[..1]), Err(DisclosureError::TooLarge));
    assert_eq!(delta(&log, 0), Err(DisclosureError::TooLarge));
}

#[test]
fn delegation_needs_a_matching_task_pin_and_media_is_never_silently_dropped() {
    let pin = SourcePin {
        source: "parent/1".into(),
        purpose: Purpose::Task,
        content: BlobRef::of(b"check"),
    };
    let goal = Goal::Delegated(Export {
        pin: &pin,
        text: "check",
    });
    assert_eq!(
        brief(Brief { goal, ..spec() }, &[]),
        Err(DisclosureError::Unauthorized)
    );
    let granted = brief(
        Brief {
            goal,
            grants: std::slice::from_ref(&pin),
            ..spec()
        },
        &[],
    )
    .unwrap();
    assert!(granted.prompt.contains("parent/1"));
    let log = [record(
        1,
        Entry::Input {
            receipt: ReceiptId(Uuid::from_u128(1)),
            author: Author::Owner,
            parts: vec![Part::Media {
                mime: "image/png".into(),
                blob: BlobRef::of(b"x"),
            }],
        },
    )];
    assert_eq!(delta(&log, 0), Err(DisclosureError::Media));
    assert_eq!(brief(spec(), &log), Err(DisclosureError::Media));
}

#[test]
fn owner_quotes_exclude_decline_reasons() {
    let log = [
        input(1, "previous"),
        record(
            2,
            Entry::Verdict {
                gate: crate::session::GateId(Uuid::from_u128(2)),
                by: crate::entry::Actor::Owner,
                answer: crate::entry::Answer::DeclineWithReason("private correction".into()),
            },
        ),
        input(3, "latest"),
    ];
    let package = brief(
        Brief {
            max_owner_quotes: 10,
            ..spec()
        },
        &log,
    )
    .unwrap();
    assert!(package.prompt.contains("previous"));
    assert!(!package.prompt.contains("private correction"));
}
