use super::*;
use memory::assert_no_statement;
use miumiu_core::entry::ModelItem;
use mmdb::{ReadView, SessionHit, SessionSearch};

fn submitted(id: SessionId, text: &str) -> [ChangeSet; 2] {
    let head = head(id);
    let actor = SessionView::new(head.record().clone());
    let mut sub = input(1);
    sub.parts = vec![Part::Text(text.into())];
    [
        ChangeSet::open(&head),
        decide(&actor, Command::Submit(sub), &supplied()).unwrap(),
    ]
}

fn session(db: &Store, id: SessionId, text: &str) -> SessionView {
    db.commit_tree(&submitted(id, text)).unwrap();
    db.snapshot().session(id).unwrap().unwrap()
}

fn hits(view: &ReadView, query: &str) -> Vec<SessionHit> {
    view.search_sessions(query, 50).unwrap().hits
}

fn text_hit(root: SessionId, text: &str) -> SessionHit {
    SessionHit {
        root,
        title: false,
        excerpt: Some(text.into()),
    }
}

fn title_hit(root: SessionId) -> SessionHit {
    SessionHit {
        root,
        title: true,
        excerpt: None,
    }
}

#[test]
fn only_direct_input_and_owner_verdicts_can_match_or_supply_an_excerpt() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let mut actor = session(&db, sid(1), "Plan 上海出行");
    for command in [
        event(Event::ReserveModel { metered: false }),
        event(Event::Model {
            id: None,
            items: vec![ModelItem::Text("modelonly".into())],
            usage: Usage::default(),
        }),
        event(Event::Intent(intent())),
        event(Event::Tool {
            call: intent().call,
            attempt: 1,
            completion: Completion::Ok("toolonly".into()),
        }),
        event(Event::Gate(Ask::Question {
            text: "questiononly".into(),
        })),
        Command::Answer(
            supplied().ids.gate.unwrap(),
            1,
            Answer::Text("Plan Tuesday".into()),
        ),
        event(Event::Finish(Outcome::Completed, Usage::default())),
    ] {
        apply(&db, &mut actor, command);
    }
    let mut quote = input(2);
    quote.author = Author::Quote;
    quote.parts = vec![Part::Text("quoteonly".into())];
    apply(&db, &mut actor, Command::Submit(quote));

    let mut other = start(&db, sid(2));
    let mut env = supplied();
    let gate = GateId(Uuid::from_u128(11));
    env.ids.gate = Some(gate);
    let ask = event(Event::Gate(Ask::Approval {
        call: intent().call,
        description: "approvalonly".into(),
        subject: None,
        request: None,
    }));
    let gate_change = decide(&other, ask, &env).unwrap();
    db.commit(&gate_change).unwrap();
    other.apply(gate_change).unwrap();
    apply(
        &db,
        &mut other,
        Command::Answer(gate, 1, Answer::DeclineWithReason("只读 please".into())),
    );

    let view = db.snapshot();
    for word in [
        "modelonly",
        "toolonly",
        "quoteonly",
        "questiononly",
        "approvalonly",
    ] {
        assert!(hits(&view, word).is_empty(), "{word}");
    }
    assert_eq!(hits(&view, "上海出"), [text_hit(sid(1), "Plan 上海出行")]);
    assert_eq!(hits(&view, "海"), [text_hit(sid(1), "Plan 上海出行")]);
    assert!(hits(&view, "上行").is_empty());
    assert_eq!(hits(&view, "PLAN!"), [text_hit(sid(1), "Plan Tuesday")]);
    assert_eq!(hits(&view, "上海 tue"), [text_hit(sid(1), "Plan Tuesday")]);
    assert_eq!(hits(&view, "只读"), [text_hit(sid(2), "只读 please")]);
    assert!(hits(&view, "plan please").is_empty());
}

#[test]
fn final_word_prefix_and_exact_terms_rank_full_then_partial_titles_then_newest() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    for (id, title, text) in [
        (1, "rust engine", "no match"),
        (2, "Rust", "engineer"),
        (3, "Other", "rust engine"),
        (4, "Other", "rust engine engineering"),
        (5, "rustic", "engineer"),
    ] {
        session(&db, sid(id), text);
        db.commit_title(sid(id), Some(title)).unwrap();
    }
    let view = db.snapshot();
    let expected = [
        title_hit(sid(1)),
        text_hit(sid(2), "engineer"),
        text_hit(sid(4), "rust engine engineering"),
        text_hit(sid(3), "rust engine"),
    ];
    assert_eq!(hits(&view, " Rust eng "), expected);
    assert_eq!(hits(&view, "Rust Rust eng"), expected);
    let exact = hits(&view, "Rust engine.");
    assert_eq!(exact[0], expected[0]);
    assert_eq!(exact[1..], expected[2..]);
    assert!(hits(&view, "Rus eng").is_empty());
    assert!(hits(&view, "Rust eng!").is_empty());
    let limited = view.search_sessions("rust eng", 2).unwrap();
    assert_eq!(limited.hits, expected[..2]);
    assert!(!limited.truncated);
}

#[test]
fn retitle_and_clear_change_only_the_title_in_the_new_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let id = sid(1);
    session(&db, id, "body");
    db.commit_title(id, Some("oldlabel body")).unwrap();
    let before = db.snapshot();
    db.commit_title(id, Some("newlabel")).unwrap();
    let renamed = db.snapshot();
    assert_eq!(hits(&before, "body"), [title_hit(id)]);
    assert_eq!(hits(&renamed, "body"), [text_hit(id, "body")]);
    assert!(hits(&renamed, "oldlabel").is_empty());
    assert_eq!(hits(&renamed, "newlabel"), [title_hit(id)]);
    db.commit_title(id, None).unwrap();
    assert_eq!(hits(&db.snapshot(), "body"), [text_hit(id, "body")]);
    assert!(hits(&db.snapshot(), "newlabel").is_empty());
    drop((before, renamed, db));
    assert_no_statement(&path, b"oldlabel");
    assert_no_statement(&path, b"newlabel");
}

#[test]
fn expiry_keeps_only_title_and_purge_cleans_both_directions_for_live_and_expired_logs() {
    use fjall::{KeyspaceCreateOptions, Readable, SingleWriterTxDatabase};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let expired = SessionId(Uuid::new_v4());
    let live = SessionId(Uuid::new_v4());
    let survivor = SessionId(Uuid::new_v4());
    let mut targets = vec![];
    for (id, text, title) in [
        (expired, "expiredtext shared", "expiredtitle"),
        (live, "livetext shared", "livetitle"),
    ] {
        let mut actor = session(&db, id, text);
        db.commit_title(id, Some(title)).unwrap();
        apply(
            &db,
            &mut actor,
            event(Event::Finish(Outcome::Completed, Usage::default())),
        );
        targets.push((id, actor.state.version));
    }
    session(&db, survivor, "Shared");
    db.commit_title(survivor, Some("Kept")).unwrap();
    let before = db.snapshot();
    assert_eq!(hits(&before, "shared").len(), 3);
    db.expire(&targets[..1], 10).unwrap();
    assert_eq!(hits(&before, "expiredtext").len(), 1);
    assert!(hits(&db.snapshot(), "expiredtext").is_empty());
    assert_eq!(hits(&db.snapshot(), "expiredtitle"), [title_hit(expired)]);
    drop((before, db));
    assert_no_statement(&path, b"expiredtext");

    let db = Store::open(&path).unwrap();
    targets[0].1 = db.snapshot().state(expired).unwrap().unwrap().version;
    db.purge(&targets).unwrap();
    assert_eq!(
        hits(&db.snapshot(), "shared"),
        [text_hit(survivor, "Shared")]
    );
    assert!(hits(&db.snapshot(), "expiredtitle").is_empty());
    assert!(hits(&db.snapshot(), "livetitle").is_empty());
    drop(db);
    for token in ["expiredtitle", "expiredtext", "livetitle", "livetext"] {
        assert_no_statement(&path, token.as_bytes());
    }
    let engine = SingleWriterTxDatabase::builder(&path).open().unwrap();
    assert!(engine.keyspace_exists("session_terms"));
    let space = engine
        .keyspace("session_terms", KeyspaceCreateOptions::default)
        .unwrap();
    let snapshot = engine.read_tx();
    let mut count = 0;
    for row in snapshot.iter(&space) {
        let (key, value) = row.into_inner().unwrap();
        for id in [expired, live] {
            let raw = id.0.into_bytes();
            let inverted = raw.map(|b| !b);
            for bytes in [key.as_ref(), value.as_ref()] {
                assert!(!bytes.windows(16).any(|w| w == raw || w == inverted));
            }
        }
        count += 1;
    }
    assert_eq!(count, 4);
}

#[test]
fn invalid_queries_fail_before_scanning_and_only_sixteen_distinct_terms_are_required() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let words = "a b c d e f g h i j k l m n o p";
    session(&db, sid(1), words);
    let view = db.snapshot();
    for (query, limit) in [
        ("", 1),
        (" \t ", 10),
        (&"中".repeat(86), 1),
        ("a", 0),
        ("a", 51),
    ] {
        assert!(matches!(
            view.search_sessions(query, limit),
            Err(StoreError::Invalid(_))
        ));
    }
    assert_eq!(
        view.search_sessions("。 !?", 1).unwrap(),
        SessionSearch {
            hits: vec![],
            truncated: false
        }
    );
    assert!(view.search_sessions(&"a".repeat(256), 50).is_ok());
    assert_eq!(
        hits(&view, &format!("{words} absent")),
        [text_hit(sid(1), words)]
    );
    assert!(hits(&view, "a a b c d e f g h i j k l m n o absent").is_empty());
}

#[test]
fn each_title_and_multipart_entry_has_one_utf8_budget_and_excerpts_preserve_original_case() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    let id = sid(1);
    let mut actor = start(&db, id);
    apply(
        &db,
        &mut actor,
        event(Event::Finish(Outcome::Completed, Usage::default())),
    );
    let mut sub = input(2);
    let mut first = format!("{} ÉCole_Season {} ", "İ".repeat(300), "界".repeat(100));
    first.push_str(&" ".repeat(16 * 1024 - 1 - first.len()));
    sub.parts = vec![
        Part::Text(format!("{first}汉outside")),
        Part::Text("nextpart".into()),
    ];
    apply(&db, &mut actor, Command::Submit(sub));
    db.commit_title(
        id,
        Some(&format!("label{}汉unindexed", " ".repeat(16 * 1024 - 6))),
    )
    .unwrap();
    let view = db.snapshot();
    for query in ["éco", "école_", "École_s"] {
        let found = hits(&view, query);
        let excerpt = found[0].excerpt.as_ref().unwrap();
        assert!(excerpt.contains("ÉCole_Season") && excerpt.len() <= 160);
    }
    assert_eq!(hits(&view, "label"), [title_hit(id)]);
    for query in ["汉", "outside", "nextpart", "unindexed"] {
        assert!(hits(&view, query).is_empty(), "{query}");
    }
}

#[test]
fn stale_second_change_rolls_back_new_postings_and_forward_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    let [open, submit] = submitted(sid(1), "rollbackword");
    db.commit(&open).unwrap();
    assert!(matches!(
        db.commit_tree(&[submit.clone(), submit]),
        Err(StoreError::Stale)
    ));
    assert!(hits(&db.snapshot(), "rollbackword").is_empty());
    drop(db);
    assert_no_statement(&path, b"rollbackword");
}

#[test]
fn common_driver_is_bounded_newest_first_but_a_rare_term_finds_the_oldest_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = Store::create(dir.path().join("db")).unwrap();
    for start in (2..=4097).step_by(256) {
        let changes: Vec<_> = (start..start + 256)
            .flat_map(|n| submitted(sid(n), "common"))
            .collect();
        db.commit_tree(&changes).unwrap();
    }
    assert!(
        !db.snapshot()
            .search_sessions("common", 1)
            .unwrap()
            .truncated
    );
    session(&db, sid(1), "common rare");
    let view = db.snapshot();
    let page = view.search_sessions("common", 2).unwrap();
    assert!(page.truncated);
    assert_eq!(
        page.hits,
        [text_hit(sid(4097), "common"), text_hit(sid(4096), "common")]
    );
    let rare = view.search_sessions("common rare", 2).unwrap();
    assert!(!rare.truncated);
    assert_eq!(rare.hits, [text_hit(sid(1), "common rare")]);
}

#[test]
fn only_returned_text_hits_read_logs_and_orphaned_postings_fail_closed() {
    use fjall::{KeyspaceCreateOptions, Readable, SingleWriterTxDatabase};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let db = Store::create(&path).unwrap();
    session(&db, sid(1), "match");
    session(&db, sid(2), "match");
    session(&db, sid(3), "orphan");
    db.commit_title(sid(1), Some("match")).unwrap();
    drop(db);

    // Damage both logs. The title winner and the excluded runner-up must
    // still be rankable without loading either original.
    let engine = SingleWriterTxDatabase::builder(&path).open().unwrap();
    let log = engine
        .keyspace("log", KeyspaceCreateOptions::default)
        .unwrap();
    let sessions = engine
        .keyspace("sessions", KeyspaceCreateOptions::default)
        .unwrap();
    let mut tx = engine.write_tx();
    for row in tx.iter(&log) {
        tx.remove(&log, row.key().unwrap());
    }
    tx.remove(&sessions, sid(3).0.as_bytes());
    tx.commit().unwrap();
    drop((log, sessions, engine));

    let view = Store::open(&path).unwrap().snapshot();
    assert_eq!(
        view.search_sessions("match", 1).unwrap().hits,
        [title_hit(sid(1))]
    );
    assert!(matches!(
        view.search_sessions("match", 2),
        Err(StoreError::Corrupt("missing search entry"))
    ));
    assert!(matches!(
        view.search_sessions("orphan", 1),
        Err(StoreError::Corrupt("search posting without session"))
    ));
}
