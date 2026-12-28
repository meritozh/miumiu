use super::*;
use futures::stream;
use tokio::sync::Notify;
use wire::Cursor;

#[test]
fn watches_deliver_session_entries_and_inbox_hints_in_order() {
    let fake = Fake::commands(|_| panic!("unexpected command")).watches(|topic| {
        let sample = fixture();
        let frames = match topic {
            StreamTopic::SessionWatch {
                session_id,
                from: None,
            } => {
                assert_eq!(json!(session_id), sample["snapshot"]["data"]["head"]["id"]);
                vec![sample["snapshot"].clone(), sample["delta"].clone()]
            }
            StreamTopic::InboxWatch { from: Some(cursor) } => {
                assert_eq!(cursor.era, sample["inbox"]["era"]);
                assert_eq!(cursor.cursor, 4);
                let mut hints = sample["inbox"].clone();
                hints["previous"] = hints["cursor"].clone();
                hints["data"]["gates"] = json!([]);
                hints["data"]["hints"]["settings"] = json!(1);
                vec![sample["inbox"].clone(), hints]
            }
            _ => panic!("wrong resume cursor"),
        };
        stream::iter(frames)
            .map(event)
            .chain(stream::pending())
            .boxed()
    });
    exercise(
        fake,
        r#"
        const entries = [], hints = [];
        function show() { result.set(entries.join(",") + " / " + hints.join(",")) }
        const stopSession = api.watchSession(session, null, raw => {
            const frame = JSON.parse(raw);
            entries.push(...frame.data.entries.map(entry => entry.seq));
            if (frame.data.entries.at(-1).kind === "turnEnd") stopSession();
            show();
        });
        const from = JSON.stringify({era: fixture.inbox.era, cursor: 4});
        const stopInbox = api.watchInbox(from, raw => {
            const frame = JSON.parse(raw);
            hints.push(frame.data.gates.length + ":" + frame.data.hints.settings);
            if (hints.length === 2) stopInbox();
            show();
        });
    "#,
        |app| {
            app.wait_for("1,2,3,4,5,6,7,8 / 1:0,0:1").unwrap();
        },
    );
}

/// Stall the first callback on a command. Release it only when the burst
/// has been consumed or the reader has requested a new snapshot.
fn stalled_watch(
    first: Value,
    burst: Vec<Value>,
    second: Vec<Value>,
    script: &str,
    expected: &str,
) -> Vec<Option<Cursor>> {
    let entered = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let observed = Arc::new(Mutex::new(Vec::new()));
    let requests = observed.clone();
    let (start, finish) = (entered.clone(), finished.clone());
    let fake = Fake {
        phase: CorePhase::Ready,
        command: Box::new(move |request| {
            assert!(matches!(request, Request::ListSessions));
            start.notify_one();
            let finish = finish.clone();
            async move {
                finish.notified().await;
                Ok(Response::Sessions(vec![]))
            }
            .boxed()
        }),
        watch: Box::new(move |topic| {
            let from = match topic {
                StreamTopic::SessionWatch { from, .. } | StreamTopic::InboxWatch { from } => from,
            };
            let mut requests = requests.lock().unwrap();
            requests.push(from);
            if requests.len() > 1 {
                finished.notify_one();
                return stream::iter(second.clone())
                    .map(event)
                    .chain(stream::pending())
                    .boxed();
            }
            let start = entered.clone();
            let finish = finished.clone();
            let burst = burst.clone();
            stream::iter([event(first.clone())])
                .chain(
                    stream::once(async move {
                        start.notified().await;
                        stream::iter(burst).map(event)
                    })
                    .flatten(),
                )
                .chain(stream::once(async move {
                    finish.notify_one();
                    Err(RpcError::Unavailable("end of burst".into()))
                }))
                .boxed()
        }),
    };
    exercise(fake, script, |app| {
        app.wait_for(&format!("text:{expected}")).unwrap();
    });
    let result = observed.lock().unwrap().clone();
    result
}
#[test]
fn a_draft_burst_coalesces_before_the_next_committed_page() {
    let sample = fixture();
    let mut burst = Vec::new();
    for i in 1..=100 {
        burst.push(json!({
            "era":sample["snapshot"]["era"], "previous":3, "cursor":3,
            "data":{"head":null, "entries":[], "draft":{"turn":1, "text":i.to_string()}}
        }));
    }
    burst.push(sample["delta"].clone());
    let queries = stalled_watch(
        sample["snapshot"].clone(),
        burst,
        vec![],
        r#"
        const seen = [];
        const stop = api.watchSession(session, null, async raw => {
            const frame = JSON.parse(raw);
            if (frame.type === "stream_error") {
                stop();
                result.set(seen.join(" ") + " closed");
                return;
            }
            seen.push(frame.cursor + ":" + (frame.data.draft?.text ?? "clear"));
            result.set(seen.join(" "));
            if (frame.previous === null) await api.listSessions();
        });
    "#,
        "3:clear 3:100 8:clear closed",
    );
    assert_eq!(queries, [None]);
}

#[test]
fn an_overflow_discards_queued_deltas_and_reopens_without_a_cursor() {
    let sample = fixture();
    let mut snapshot = sample["snapshot"].clone();
    let mut burst = Vec::new();
    for entry in sample["delta"]["data"]["entries"].as_array().unwrap() {
        let seq = entry["seq"].as_u64().unwrap();
        burst.push(json!({
            "era":snapshot["era"], "previous":seq-1, "cursor":seq,
            "data":{"head":null, "entries":[entry], "draft":null}
        }));
        snapshot["data"]["entries"]
            .as_array_mut()
            .unwrap()
            .push(entry.clone());
        snapshot["cursor"] = json!(seq);
    }
    let queries = stalled_watch(
        sample["snapshot"].clone(),
        burst,
        vec![snapshot],
        r#"
        const seen = [];
        const stop = api.watchSession(session, null, async raw => {
            const frame = JSON.parse(raw);
            seen.push((frame.previous === null ? "snapshot" : "delta") + frame.cursor);
            if (frame.cursor === 3) await api.listSessions();
            if (frame.cursor === 8) {
                stop();
                result.set(seen.join(" ") + " " + frame.data.entries.at(-1).kind);
            }
        });
    "#,
        "snapshot3 snapshot8 turnEnd",
    );
    assert_eq!(queries.len(), 2);
    assert!(queries.iter().all(|q| q.is_none()));
}

#[test]
fn inbox_overflow_replaces_gates_before_delivering_new_hints() {
    let inbox = fixture()["inbox"].clone();
    let mut burst = Vec::new();
    let mut hints = inbox["data"]["hints"].clone();
    for previous in 5..12 {
        hints["sessions"] = json!(previous + 1);
        burst.push(json!({
            "era":inbox["era"], "previous":previous, "cursor":previous+1,
            "data":{"gates":[], "hints":hints}
        }));
    }
    let mut reset = json!({
        "era":inbox["era"], "previous":null, "cursor":12,
        "data":{"gates":[], "hints":hints}
    });
    let mut recovery = vec![reset.clone()];
    reset["previous"] = json!(12);
    reset["data"]["hints"]["settings"] = json!(1);
    recovery.push(reset);
    let queries = stalled_watch(
        inbox,
        burst,
        recovery,
        r#"
        const seen = [];
        const stop = api.watchInbox(null, async raw => {
            const frame = JSON.parse(raw);
            const kind = frame.previous === null ? "snapshot" : "delta";
            seen.push(kind + frame.cursor + ":" + frame.data.gates.length);
            if (frame.cursor === 5) await api.listSessions();
            if (frame.data.hints.settings === 1) {
                stop();
                result.set(seen.join(" "));
            }
        });
    "#,
        "snapshot5:1 snapshot12:0 delta12:0",
    );
    assert_eq!(queries.len(), 2);
    assert!(queries.iter().all(|q| q.is_none()));
}

#[test]
fn unsubscribing_releases_an_idle_watch_without_stopping_the_turn() {
    struct Connection(Arc<Notify>);
    impl Drop for Connection {
        fn drop(&mut self) {
            self.0.notify_one()
        }
    }
    let closed = Arc::new(Notify::new());
    let disconnected = closed.clone();
    let fake = Fake {
        phase: CorePhase::Ready,
        command: Box::new(move |r| {
            assert!(matches!(r, Request::ListSessions));
            let closed = closed.clone();
            async move {
                closed.notified().await;
                Ok(Response::Sessions(vec![]))
            }
            .boxed()
        }),
        watch: Box::new(move |_| {
            let held = Connection(disconnected.clone());
            stream::iter([event(fixture()["snapshot"].clone())])
                .chain(stream::once(async move {
                    let _held = held;
                    std::future::pending().await
                }))
                .boxed()
        }),
    };
    exercise(
        fake,
        r#"
        const stop = api.watchSession(session, null, raw => {
            if (JSON.parse(raw).cursor !== 3) throw Error("unexpected frame");
            stop();
            api.listSessions().then(() => result.set("disconnected"));
        });
    "#,
        |app| {
            app.wait_for("disconnected").unwrap();
        },
    );
}
