use super::{exercise, fixture};
use axum::{body::Body, extract::Query, routing::get, Json, Router};
use futures::{stream, StreamExt};
use miumiu_client::WatchQuery;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

fn sse(frame: &Value) -> String {
    format!("data: {frame}\n\n")
}

fn watch_path() -> String {
    let id = &fixture()["snapshot"]["data"]["head"]["id"];
    format!("/v2/sessions/{}/watch", id.as_str().unwrap())
}

#[test]
fn watches_deliver_session_entries_and_inbox_hints_in_order() {
    let sample = fixture();
    let events = sse(&sample["snapshot"]) + &sse(&sample["delta"]);
    let mut inbox = sample["inbox"].clone();
    let mut hints = sse(&inbox);
    inbox["previous"] = inbox["cursor"].clone();
    inbox["data"]["gates"] = json!([]);
    inbox["data"]["hints"]["settings"] = json!(1);
    hints += &sse(&inbox);
    let routes = Router::new()
        .route(
            &watch_path(),
            get(move |Query(q): Query<WatchQuery>| async move {
                assert!(q.era.is_none() && q.from.is_none());
                events
            }),
        )
        .route(
            "/v2/inbox/watch",
            get(move |Query(q): Query<WatchQuery>| async move {
                assert_eq!(q.era.unwrap(), fixture()["inbox"]["era"]);
                assert_eq!(q.from, Some(4));
                hints
            }),
        );
    exercise(
        routes,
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

/// Hold the first JS callback open on a real command. Only then emit the
/// burst. The second watch request releases the callback, proving recovery
/// cannot depend on the engine draining the stalled queue.
fn stalled_watch(
    path: &str,
    first: Value,
    burst: String,
    second: String,
    script: &str,
    expected: &str,
) -> Vec<WatchQuery> {
    let entered = Arc::new(Notify::new());
    let reopened = Arc::new(Notify::new());
    let observed = Arc::new(Mutex::new(Vec::new()));
    let requests = observed.clone();
    let (start, finish) = (entered.clone(), reopened.clone());
    let command = get(move || async move {
        start.notify_one();
        finish.notified().await;
        Json(json!([]))
    });
    let watch = get(move |Query(q): Query<WatchQuery>| {
        let mut requests = requests.lock().unwrap();
        requests.push(q);
        let count = requests.len();
        let (entered, reopened) = (entered.clone(), reopened.clone());
        let (first, burst, second) = (sse(&first), burst.clone(), second.clone());
        async move {
            if count == 1 {
                let frames = stream::once(async move { Ok::<_, Infallible>(first) }).chain(
                    stream::once(async move {
                        entered.notified().await;
                        Ok(burst)
                    }),
                );
                return Body::from_stream(frames);
            }
            reopened.notify_one();
            let frames =
                stream::once(async move { Ok::<_, Infallible>(second) }).chain(stream::pending());
            Body::from_stream(frames)
        }
    });
    let routes = Router::new()
        .route("/v2/sessions", command)
        .route(path, watch);
    exercise(routes, script, |app| {
        app.wait_for(&format!("text:{expected}")).unwrap();
    });
    Arc::try_unwrap(observed).unwrap().into_inner().unwrap()
}

#[test]
fn a_draft_burst_coalesces_before_the_next_committed_page() {
    let sample = fixture();
    let mut burst = String::new();
    for i in 1..=100 {
        burst += &sse(&json!({
            "era":sample["snapshot"]["era"], "previous":3, "cursor":3,
            "data":{"head":null, "entries":[], "draft":{"turn":1, "text":i.to_string()}}
        }));
    }
    burst += &sse(&sample["delta"]);
    let queries = stalled_watch(
        &watch_path(),
        sample["snapshot"].clone(),
        burst,
        "event: error\ndata: failed\n\n".to_string(),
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
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[1].from, Some(8));
    assert_eq!(queries[1].era.as_ref().unwrap(), &sample["delta"]["era"]);
}

#[test]
fn an_overflow_discards_queued_deltas_and_reopens_without_a_cursor() {
    let sample = fixture();
    let mut snapshot = sample["snapshot"].clone();
    let mut burst = String::new();
    for entry in sample["delta"]["data"]["entries"].as_array().unwrap() {
        let seq = entry["seq"].as_u64().unwrap();
        burst += &sse(&json!({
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
        &watch_path(),
        sample["snapshot"].clone(),
        burst,
        sse(&snapshot),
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
    assert!(queries.iter().all(|q| q.era.is_none() && q.from.is_none()));
}

#[test]
fn inbox_overflow_replaces_gates_before_delivering_new_hints() {
    let inbox = fixture()["inbox"].clone();
    let mut burst = String::new();
    let mut hints = inbox["data"]["hints"].clone();
    for previous in 5..12 {
        hints["sessions"] = json!(previous + 1);
        burst += &sse(&json!({
            "era":inbox["era"], "previous":previous, "cursor":previous+1,
            "data":{"gates":[], "hints":hints}
        }));
    }
    let mut reset = json!({
        "era":inbox["era"], "previous":null, "cursor":12,
        "data":{"gates":[], "hints":hints}
    });
    let mut recovery = sse(&reset);
    reset["previous"] = json!(12);
    reset["data"]["hints"]["settings"] = json!(1);
    recovery += &sse(&reset);
    let queries = stalled_watch(
        "/v2/inbox/watch",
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
    assert!(queries.iter().all(|q| q.era.is_none() && q.from.is_none()));
}

#[test]
fn unsubscribing_releases_an_idle_watch_without_stopping_the_turn() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Connection(Arc<Notify>);
    impl Drop for Connection {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    let closed = Arc::new(Notify::new());
    let disconnected = closed.clone();
    let watch = get(move || async move {
        let first = sse(&fixture()["snapshot"]);
        let connection = Connection(disconnected);
        let idle = stream::once(async move {
            let _connection = connection;
            futures::future::pending::<Result<String, Infallible>>().await
        });
        let frames = stream::once(async move { Ok(first) }).chain(idle);
        Body::from_stream(frames)
    });
    let cancelled = Arc::new(AtomicBool::new(false));
    let turn = cancelled.clone();
    let routes = Router::new()
        .route(&watch_path(), watch)
        .route(
            "/v2/sessions/{id}/stop",
            axum::routing::post(move || async move {
                turn.store(true, Ordering::Release);
                Json(())
            }),
        )
        .route(
            "/v2/sessions",
            get(move || async move {
                closed.notified().await;
                Json(json!([]))
            }),
        );
    exercise(
        routes,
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
    assert!(!cancelled.load(Ordering::Acquire));
}
