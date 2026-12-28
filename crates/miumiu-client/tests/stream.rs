use axum::{extract::Query, http::HeaderMap, routing::get, Json, Router};
use futures::StreamExt;
use miumiu_client::*;
use miumiu_contracts::daemon::{
    daemon_identity_proof, DAEMON_HEALTH_NONCE_HEADER, DAEMON_IDENTITY_PROOF_HEADER,
};
use plugin_config::RuntimePaths;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

#[tokio::test]
async fn disconnect_resumes_last_delivery_but_gap_and_era_jump_require_new_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let cap = paths.memory_operator_capability();
    std::fs::write(&cap, "a".repeat(64)).unwrap();
    std::fs::set_permissions(&cap, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&paths.config, json!({"daemon":{"port":port}}).to_string()).unwrap();
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/v2.json")).unwrap();
    let root = paths.root.clone();
    let mut bootstrap = fixture["bootstrap"].clone();
    bootstrap["dataRoot"] = json!(root);
    let session =
        serde_json::from_value(fixture["snapshot"]["data"]["head"]["id"].clone()).unwrap();
    let snapshot = fixture["snapshot"].clone();
    let delta = fixture["delta"].clone();
    let inbox = fixture["inbox"].clone();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let queries = observed.clone();
    let app = Router::new()
        .route(
            "/health",
            get(move |headers: HeaderMap| {
                let proof = daemon_identity_proof(
                    &"a".repeat(64),
                    API_VERSION,
                    &root,
                    headers[DAEMON_HEALTH_NONCE_HEADER].to_str().unwrap(),
                );
                async move {
                    (
                        [(DAEMON_IDENTITY_PROOF_HEADER, proof)],
                        Json(json!({"apiVersion":3,"pid":123,"version":"test","status":"ok"})),
                    )
                }
            }),
        )
        .route("/v2/bootstrap", get(move || async move { Json(bootstrap) }))
        .route(
            "/v2/inbox/watch",
            get(move |Query(q): Query<WatchQuery>| {
                let mut frame = inbox.clone();
                frame["previous"] = json!(q.from);
                async move { format!("data: {frame}\n\n") }
            }),
        )
        .route(
            "/v2/sessions/{id}/watch",
            get(move |Query(q): Query<WatchQuery>| {
                let mut queries = queries.lock().unwrap();
                queries.push((q.era, q.from));
                let mut frame = match queries.len() {
                    1 | 3 | 5 | 7 => snapshot.clone(),
                    _ => delta.clone(),
                };
                match queries.len() {
                    2 => frame["previous"] = json!(2),
                    4 => frame["era"] = json!("new"),
                    6 => frame["data"]["entries"][0]["seq"] = json!(5),
                    _ => {}
                }
                async move { format!(": heartbeat\r\n\r\ndata: {frame}\r\n\r\ndata: partial") }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let client = Client::connect(&paths).await.unwrap();
    let mut stream = client.watch(session, None);
    for cursor in [3, 3, 3, 3, 8] {
        let frame = tokio::time::timeout(Duration::from_secs(4), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(frame.cursor, cursor);
        assert_eq!(frame.is_snapshot(), cursor == 3);
    }
    let era = fixture["snapshot"]["era"].as_str().unwrap();
    let resume = (Some(era.to_string()), Some(3));
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        [
            (None, None),
            resume.clone(),
            (None, None),
            resume.clone(),
            (None, None),
            resume.clone(),
            (None, None),
            resume
        ]
    );
    drop(stream);
    // A new process may have the very same era, cursor and settings hint.
    let mut inbox = client.inbox(Some(Cursor {
        era: era.into(),
        cursor: 4,
    }));
    let resumed = inbox.next().await.unwrap().unwrap();
    assert_eq!(resumed.previous, Some(4));
    let restarted = tokio::time::timeout(Duration::from_secs(4), inbox.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(restarted.position(), resumed.position());
    assert_eq!(restarted.data.hints, resumed.data.hints);
    assert!(restarted.is_snapshot());
    drop(inbox);
    server.abort();
    let _ = server.await;
}
