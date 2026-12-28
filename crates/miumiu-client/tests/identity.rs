use axum::{http::HeaderMap, routing::get, Json, Router};
use miumiu_client::{Client, Error, Health, API_VERSION};
use miumiu_contracts::daemon::{DAEMON_HEALTH_NONCE_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER};
use plugin_config::RuntimePaths;
use std::os::unix::fs::PermissionsExt;
use tokio::net::TcpListener;

#[tokio::test]
async fn unproven_or_stale_listener_receives_no_credentials() {
    for version in [2, API_VERSION] {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let cap = paths.memory_operator_capability();
        std::fs::write(&cap, "a".repeat(64)).unwrap();
        std::fs::set_permissions(&cap, std::fs::Permissions::from_mode(0o600)).unwrap();
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        std::fs::write(
            &paths.config,
            serde_json::json!({"daemon":{"port":port,"authToken":"test-token"}}).to_string(),
        )
        .unwrap();
        let app = Router::new().route(
            "/health",
            get(move |headers: HeaderMap| async move {
                assert!(headers.contains_key(DAEMON_HEALTH_NONCE_HEADER));
                assert!(!headers.contains_key(MEMORY_OPERATOR_CAPABILITY_HEADER));
                assert!(!headers.contains_key("authorization"));
                Json(Health {
                    version: "fixture".into(),
                    api_version: version,
                    status: "ok".into(),
                    pid: 1,
                })
            }),
        );
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let result = Client::connect(&paths).await;
        assert!(matches!(
            (version, result),
            (2, Err(Error::Version)) | (API_VERSION, Err(Error::Identity))
        ));
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn startup_reproves_identity_through_bootstrap_then_rejects_a_wrong_root() {
    use axum::{http::StatusCode, response::IntoResponse};
    use miumiu_contracts::daemon::{daemon_identity_proof, DAEMON_IDENTITY_PROOF_HEADER};
    use std::{
        path::Path,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    let dir = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    std::fs::write(
        &paths.config,
        serde_json::json!({"daemon":{"port":port}}).to_string(),
    )
    .unwrap();
    let cap = paths.memory_operator_capability();
    std::fs::write(&cap, "a".repeat(64)).unwrap();
    std::fs::set_permissions(&cap, std::fs::Permissions::from_mode(0o600)).unwrap();
    let probes = Arc::new(AtomicUsize::new(0));
    let observed = probes.clone();
    let root = paths.root.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/v2.json")).unwrap();
    let mut bootstrap = fixture["bootstrap"].clone();
    bootstrap["dataRoot"] = serde_json::json!(root);
    let app = Router::new()
        .route(
            "/health",
            get(move |headers: HeaderMap| {
                observed.fetch_add(1, Ordering::Relaxed);
                let proof = daemon_identity_proof(
                    &"a".repeat(64),
                    API_VERSION,
                    &root,
                    headers[DAEMON_HEALTH_NONCE_HEADER].to_str().unwrap(),
                );
                async move {
                    (
                        [(DAEMON_IDENTITY_PROOF_HEADER, proof)],
                        Json(Health {
                            version: "test".into(),
                            api_version: API_VERSION,
                            status: "ok".into(),
                            pid: 123,
                        }),
                    )
                }
            }),
        )
        .route(
            "/v2/bootstrap",
            get(move || {
                let attempt = calls.fetch_add(1, Ordering::Relaxed);
                let mut value = bootstrap.clone();
                async move {
                    if attempt == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if attempt > 1 {
                        value["dataRoot"] = serde_json::json!("/wrong");
                    }
                    Json(value).into_response()
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let connect = || Client::connect_or_start(&paths, Path::new("/unused"));
    tokio::time::timeout(std::time::Duration::from_secs(5), connect())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(probes.load(Ordering::Relaxed), 2);
    assert!(matches!(connect().await, Err(Error::Identity)));
    assert_eq!(probes.load(Ordering::Relaxed), 3);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn launch_uses_the_selected_root_and_reports_an_early_exit() {
    let dir = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(dir.path().join("data").to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    std::fs::write(
        &paths.config,
        serde_json::json!({"daemon":{"port":port}}).to_string(),
    )
    .unwrap();
    let script = dir.path().join("fixture");
    std::fs::write(
        &script,
        r#"#!/bin/sh
printf '%s' "$*" > "$MIUMIU_DAEMON_DATA_ROOT/arguments"
exit 7
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    drop(socket);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        Client::connect_or_start(&paths, &script),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(Error::Local(error)) if error.to_string().contains("exited before startup"))
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("data/arguments")).unwrap(),
        "service start --foreground"
    );
}
