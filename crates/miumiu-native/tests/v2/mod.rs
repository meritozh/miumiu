use axum::{
    extract::{Path, Query, Request},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    routing::{get, patch, post, put},
    Json, Router,
};
use miumiu_client::{Expected, WorkspaceFilesQuery, API_VERSION, API_VERSION_HEADER};
use miumiu_client::daemon::{
    daemon_identity_proof, DAEMON_HEALTH_NONCE_HEADER, DAEMON_IDENTITY_PROOF_HEADER,
    MEMORY_OPERATOR_CAPABILITY_HEADER,
};
use miumiu_native::LocalDaemonHost;
use nsh_engine::EngineConfig;
use nsh_testing::Headless;
use plugin_config::RuntimePaths;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};

const FIXTURE: &str = include_str!("../../../miumiu-client/fixtures/v2.json");
const CAPABILITY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

pub(super) fn fixture() -> Value {
    serde_json::from_str(FIXTURE).unwrap()
}

fn authenticated(routes: Router, root: String) -> Router {
    routes
        .layer(middleware::from_fn(|req: Request, next: Next| async move {
            assert_eq!(req.headers()[API_VERSION_HEADER], API_VERSION.to_string());
            assert_eq!(req.headers()[MEMORY_OPERATOR_CAPABILITY_HEADER], CAPABILITY);
            assert_eq!(req.headers()["authorization"], "Bearer fake-daemon");
            next.run(req).await
        }))
        .route("/health", get(move |headers: HeaderMap| {
            assert!(!headers.contains_key(MEMORY_OPERATOR_CAPABILITY_HEADER));
            assert!(!headers.contains_key("authorization"));
            let nonce = headers[DAEMON_HEALTH_NONCE_HEADER].to_str().unwrap();
            let proof = daemon_identity_proof(CAPABILITY, API_VERSION, &root, nonce);
            async move {
                (
                    [(DAEMON_IDENTITY_PROOF_HEADER, proof)],
                    Json(json!({"status":"ok","apiVersion":API_VERSION,"pid":123,"version":"test"})),
                )
            }
        }))
}

pub(super) fn serve(
    make_routes: impl FnOnce(&RuntimePaths) -> Router,
) -> (tempfile::TempDir, tokio::runtime::Runtime) {
    let temp = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let cap = paths.memory_operator_capability();
    std::fs::write(&cap, CAPABILITY).unwrap();
    std::fs::set_permissions(&cap, std::fs::Permissions::from_mode(0o600)).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let socket = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    let config = json!({"daemon":{"port":port,"authToken":"fake-daemon"}});
    std::fs::write(&paths.config, config.to_string()).unwrap();
    let routes = authenticated(make_routes(&paths), paths.root.clone());
    runtime.spawn(async move { axum::serve(socket, routes).await.unwrap() });
    miumiu_native::install_host(Arc::new(LocalDaemonHost::with_paths(paths)));

    (temp, runtime)
}

/// Run through the generated NSH bindings and QuickJS, including promise
/// rejections and subscription cleanup. No app or user data is involved.
fn exercise(routes: Router, script: &str, check: impl FnOnce(&mut Headless)) {
    let _guard = super::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (temp, _runtime) = serve(|paths| {
        let mut bootstrap = fixture()["bootstrap"].clone();
        bootstrap["dataRoot"] = json!(paths.root);
        routes.route("/v2/bootstrap", get(move || async move { Json(bootstrap) }))
    });
    let entry = temp.path().join("App.tsx");
    std::fs::write(
        &entry,
        format!(
            r#"
        import {{ mount, signal, Text, View }} from "nsh";
        import {{ MiuMiuNative as api }} from "miumiu/native";
        const fixture = {FIXTURE};
        const session = fixture.snapshot.data.head.id;
        const result = signal("waiting");
        function App() {{ return <View><Text>{{result()}}</Text></View> }}
        mount(App);
        async function run() {{ {script} }}
        run().catch(error => result.set(String(error)));
    "#
        ),
    )
    .unwrap();
    let ui_sets = vec![nsh_base::registry(), miumiu_native::registry()];
    let bundle = nsh_testing::compile_tsx(&entry, &ui_sets).unwrap();
    let mut app = Headless::start(EngineConfig {
        ui_sets,
        ..EngineConfig::new(bundle)
    })
    .unwrap();
    check(&mut app);
    drop(app);
    miumiu_native::reset_host();
}

#[test]
fn session_commands_use_shared_payloads_and_surface_gate_conflicts() {
    let sample = fixture();
    let session = sample["snapshot"]["data"]["head"]["id"].as_str().unwrap();
    let gate = sample["inbox"]["data"]["gates"][0]["id"].as_str().unwrap();
    let requests = Arc::new(Mutex::new(vec![]));
    let (open, input, answer) = (requests.clone(), requests.clone(), requests.clone());
    let routes = Router::new()
        .route(
            "/v2/sessions",
            post(move |Json(body): Json<Value>| async move {
                open.lock().unwrap().push(body);
                Json(fixture()["snapshot"]["data"]["head"]["id"].clone())
            }),
        )
        .route(
            &format!("/v2/sessions/{session}/input"),
            post(move |Json(body): Json<Value>| async move {
                input.lock().unwrap().push(body);
                Json(json!({"status":"accepted","seq":1}))
            }),
        )
        .route(
            &format!("/v2/gates/{gate}"),
            post(move |Json(body): Json<Value>| async move {
                answer.lock().unwrap().push(body);
                (
                    StatusCode::CONFLICT,
                    Json(json!({"error":"stale","revision":2})),
                )
            }),
        );
    exercise(
        routes,
        r#"
        const id = JSON.parse(await api.openSession(JSON.stringify(fixture.open)));
        if (id !== session) throw Error("wrong session");
        let rejected = false;
        try { await api.sendInput(id, JSON.stringify({...fixture.input, unknown: 1})) }
        catch { rejected = true }
        if (!rejected) throw Error("invalid input sent");
        const receipt = JSON.parse(await api.sendInput(id, JSON.stringify(fixture.input)));
        if (receipt.status !== "accepted" || receipt.seq !== 1) throw Error("wrong receipt");
        const gate = fixture.inbox.data.gates[0];
        try { await api.submitGate(gate.id, JSON.stringify(fixture.answer)) }
        catch (error) { result.set("conflict " + error.status + " at " + error.revision) }
    "#,
        |app| {
            app.wait_for("conflict 409 at 2").unwrap();
        },
    );
    assert_eq!(
        *requests.lock().unwrap(),
        [
            sample["open"].clone(),
            sample["input"].clone(),
            sample["answer"].clone()
        ]
    );
}

#[test]
fn layout_and_memory_edits_preserve_the_displayed_revisions() {
    async fn revise(Path(id): Path<String>, Json(body): Json<Value>) -> Json<Value> {
        assert_eq!(id, fixture()["input"]["receiptId"]);
        assert_eq!(
            body,
            json!({
                "operation":fixture()["snapshot"]["data"]["head"]["id"],
                "expectedRevision":7, "text":"prefer notes"
            })
        );
        Json(json!({
            "id":id, "class":"personal", "revision":8, "tier":"owner_stated","scope":"Global",
            "text":body["text"], "forgotten":false, "revisedAtMs":100, "sources":[]
        }))
    }

    let layout = put(|Json(body): Json<Value>| async move {
        assert_eq!(
            body,
            json!({
                "format":"desktop.v1", "expectedRevision":3, "value":{"sidebar":false}
            })
        );
        Json(json!({"revision":4}))
    })
    .delete(|Query(expected): Query<Expected>| async move {
        assert_eq!(expected.expected_revision, 4);
        Json(json!({"revision":5}))
    });

    let routes = Router::new()
        .route("/v2/ui/layout", layout)
        .route("/v2/memory/{id}", patch(revise))
        .route(
            "/v2/workspace/files",
            get(|Query(q): Query<WorkspaceFilesQuery>| async move {
                assert_eq!(q.query.as_deref(), Some("a & b"));
                Json(json!({"files":["a & b.txt"]}))
            }),
        );
    exercise(
        routes,
        r#"
        const layout = {format: "desktop.v1", expectedRevision: 3, value: {sidebar: false}};
        const saved = JSON.parse(await api.putLayout(JSON.stringify(layout)));
        const removed = JSON.parse(await api.deleteLayout(JSON.stringify({expectedRevision: saved.revision})));
        const edit = {operation: session, expectedRevision: 7, text: "prefer notes"};
        const memory = JSON.parse(await api.reviseMemory(fixture.input.receiptId, JSON.stringify(edit)));
        const files = JSON.parse(await api.workspaceFiles(JSON.stringify({query: "a & b"})));
        result.set([removed.revision, memory.revision, files.files[0]].join(" "));
    "#,
        |app| {
            app.wait_for("5 8 a & b.txt").unwrap();
        },
    );
}

mod watch;

#[test]
fn review_and_confirm_share_the_wire_fixture() {
    let routes = Router::new()
        .route("/v2/memory", get(|Query(q): Query<miumiu_client::MemoryQuery>| async move {
            assert!(q.review);
            Json(fixture()["memoryPage"].clone())
        }))
        .route("/v2/memory/{id}/confirm", post(|Path(id): Path<String>, Json(body): Json<Value>| async move {
            let mut item = fixture()["memoryPage"]["memories"][0].clone();
            assert_eq!(item["id"], id);
            assert_eq!(body, fixture()["confirmMemory"]);
            item["tier"] = json!("owner_confirmed");
            item["revision"] = json!(3);
            item["text"] = body["text"].clone();
            Json(item)
        }));
    exercise(
        routes,
        r#"
        const page = JSON.parse(await api.listMemories(JSON.stringify({review: true})));
        const first = page.memories[0];
        const saved = JSON.parse(await api.confirmMemory(first.id, JSON.stringify(fixture.confirmMemory)));
        result.set([first.scope.Project, first.tier, saved.tier, saved.text].join(" "));
    "#,
        |app| {
            app.wait_for("notes inferred owner_confirmed Use plain Markdown").unwrap();
        },
    );
}
