//! An in-memory postcard peer. Commands can finish while a credited stream
//! waits, just like the real helper. No listeners, child processes or secrets.
mod watch;
use futures::{future::BoxFuture, stream::BoxStream, FutureExt, StreamExt};
use miumiu_client::{self as wire, rpc::*};
use miumiu_native::LocalDaemonHost;
use nsh_engine::EngineConfig;
use nsh_testing::Headless;
use plugin_config::RuntimePaths;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::{io::DuplexStream, sync::mpsc, task::JoinSet};

const FIXTURE: &str = include_str!("../../../miumiu-client/fixtures/desktop.json");

pub(super) fn fixture() -> Value {
    serde_json::from_str(FIXTURE).unwrap()
}

type Feed = BoxStream<'static, Reply<StreamEvent>>;
pub(super) struct Fake {
    pub phase: CorePhase,
    command: Box<dyn Fn(Request) -> BoxFuture<'static, Reply<Response>> + Send + Sync>,
    watch: Box<dyn Fn(StreamTopic) -> Feed + Send + Sync>,
}

impl Fake {
    pub fn commands(f: impl Fn(Request) -> Reply<Response> + Send + Sync + 'static) -> Self {
        Self {
            phase: CorePhase::Ready,
            command: Box::new(move |r| futures::future::ready(f(r)).boxed()),
            watch: Box::new(|_| panic!("unexpected subscription")),
        }
    }
    pub fn watches(mut self, watch: impl Fn(StreamTopic) -> Feed + Send + Sync + 'static) -> Self {
        self.watch = Box::new(watch);
        self
    }
    async fn serve(self: Arc<Self>, mut stream: DuplexStream, root: String) {
        let Ok(ClientFrame::Hello {
            protocol_version,
            data_root,
        }) = read_frame(&mut stream).await
        else {
            panic!("expected hello")
        };
        assert_eq!(protocol_version, PROTOCOL_VERSION);
        assert_eq!(data_root, root);
        write_frame(
            &mut stream,
            &ServerFrame::HelloAck {
                protocol_version,
                data_root,
                pid: 42,
                phase: self.phase.clone(),
            },
        )
        .await
        .unwrap();
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (tx, mut rx) = mpsc::channel::<ServerFrame>(32);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            while let Some(frame) = rx.recv().await {
                if write_frame(&mut writer, &frame).await.is_err() {
                    break;
                }
            }
        });
        let mut feeds = HashMap::new();
        while let Ok(frame) = read_frame(&mut reader).await {
            match frame {
                ClientFrame::Request { id, body } => {
                    let tx = tx.clone();
                    let reply = match body {
                        Request::Shutdown => futures::future::ready(Ok(Response::Unit)).boxed(),
                        _ => (self.command)(body),
                    };
                    tasks.spawn(async move {
                        let _ = tx
                            .send(ServerFrame::Response {
                                id,
                                result: reply.await,
                            })
                            .await;
                    });
                }
                ClientFrame::Subscribe { stream_id, topic } => {
                    let mut events = (self.watch)(topic);
                    let tx = tx.clone();
                    let (credit, mut demand) = mpsc::channel::<()>(1);
                    let handle = tasks.spawn(async move {
                        while demand.recv().await.is_some() {
                            let frame = match events.next().await {
                                Some(Ok(item)) => ServerFrame::StreamItem { stream_id, item },
                                other => ServerFrame::StreamEnd {
                                    stream_id,
                                    reason: match other {
                                        Some(Err(e)) => StreamEndReason::Error(e),
                                        _ => StreamEndReason::Finished,
                                    },
                                },
                            };
                            let end = matches!(frame, ServerFrame::StreamEnd { .. });
                            if tx.send(frame).await.is_err() || end {
                                break;
                            }
                        }
                    });
                    feeds.insert(stream_id, (credit, handle));
                }
                ClientFrame::StreamCredit { stream_id, permits } => {
                    assert_eq!(permits, 1);
                    let _ = feeds[&stream_id].0.try_send(());
                }
                ClientFrame::Unsubscribe { stream_id } => {
                    feeds.remove(&stream_id).unwrap().1.abort()
                }
                ClientFrame::Cancel { .. } => {}
                ClientFrame::Hello { .. } => panic!("duplicate hello"),
            }
        }
    }
}

pub(super) fn serve(
    make: impl FnOnce(&RuntimePaths) -> Fake,
) -> (tempfile::TempDir, tokio::runtime::Runtime) {
    let temp = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let fake = Arc::new(make(&paths));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let handle = runtime.handle().clone();
    let root = paths.root.clone();
    miumiu_native::install_host(Arc::new(LocalDaemonHost::with_transport(
        paths,
        move || {
            let (client, peer) = tokio::io::duplex(4096);
            handle.spawn(fake.clone().serve(peer, root.clone()));
            client
        },
    )));
    (temp, runtime)
}

pub(super) fn event(frame: Value) -> Reply<StreamEvent> {
    if frame["data"]["gates"].is_array() {
        Ok(convert::inbox_event(serde_json::from_value(frame).unwrap()))
    } else {
        convert::session_event(serde_json::from_value(frame).unwrap())
    }
}

pub(super) fn input(value: Input) -> Value {
    use base64::Engine;
    let parts = value
        .parts
        .into_iter()
        .map(|part| match part {
            InputPart::Text(text) => wire::InputPart::Text { text },
            InputPart::Image(bytes) => wire::InputPart::Image {
                base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            },
            InputPart::File { name, path } => wire::InputPart::File { name, path },
        })
        .collect();
    json!(wire::Input {
        receipt_id: value.receipt_id,
        parts,
        reply_to: value.reply_to,
        when_busy: value.when_busy,
        self_contained: value.self_contained
    })
}

pub(super) fn answer(command: GateCommand) -> Value {
    match command {
        GateCommand::Answer { revision, answer } => {
            json!(wire::GateCommand::Answer { revision, answer })
        }
        GateCommand::Resolve {
            evidence,
            resolution,
        } => json!(wire::GateCommand::Resolve {
            evidence,
            resolution
        }),
    }
}

fn exercise(fake: Fake, script: &str, check: impl FnOnce(&mut Headless)) {
    let _guard = super::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (temp, _runtime) = serve(|_| fake);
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
fn session_capabilities_preserve_both_agent_shapes() {
    for key in ["capabilities", "externalCapabilities"] {
        let fake = Fake::commands(move |request| {
            let Request::SessionCapabilities { session_id } = request else {
                panic!("unexpected request")
            };
            assert_eq!(json!(session_id), fixture()["snapshot"]["data"]["head"]["id"]);
            Ok(Response::SessionCapabilities(
                serde_json::from_value(fixture()[key].clone()).unwrap(),
            ))
        });
        exercise(
            fake,
            r#"
            const view = JSON.parse(await api.sessionCapabilities(fixture.snapshot.data.head.id));
            const expected = view.agent.builtin ? fixture.capabilities : fixture.externalCapabilities;
            result.set(JSON.stringify(view) === JSON.stringify(expected) ? "matched" : "different");
            "#,
            |app| { app.wait_for("matched").unwrap(); },
        );
    }
}

#[test]
fn session_commands_use_shared_payloads_and_surface_gate_conflicts() {
    let sample = fixture();
    let requests = Arc::new(Mutex::new(vec![]));
    let seen = requests.clone();
    let fake = Fake::commands(move |request| {
        let sample = fixture();
        let session = &sample["snapshot"]["data"]["head"]["id"];
        let mut log = seen.lock().unwrap();
        match request {
            Request::OpenSession(open) => {
                log.push(json!(convert::open(open)));
                Ok(Response::SessionOpened(
                    serde_json::from_value(session.clone()).unwrap(),
                ))
            }
            Request::SendInput {
                session_id,
                input: body,
            } => {
                assert_eq!(json!(session_id), *session);
                log.push(input(body));
                Ok(Response::Receipt(Receipt::Accepted { seq: 1 }))
            }
            Request::SubmitGate { id, command } => {
                assert_eq!(json!(id), sample["inbox"]["data"]["gates"][0]["id"]);
                log.push(answer(command));
                Err(RpcError::Conflict {
                    message: "stale".into(),
                    revision: Some(2),
                })
            }
            _ => panic!("unexpected request"),
        }
    });
    exercise(
        fake,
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
        catch (error) { result.set("conflict " + error.code + " at " + error.revision) }
    "#,
        |app| {
            app.wait_for("conflict Conflict at 2").unwrap();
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
fn search_sessions_round_trips_query_and_hits() {
    let fake = Fake::commands(|request| {
        let Request::SearchSessions(q) = request else {
            panic!("unexpected request")
        };
        assert_eq!(q.query, "deploy");
        assert_eq!(q.limit, None);
        Ok(Response::SessionSearch(
            serde_json::from_value(fixture()["sessionSearch"].clone()).unwrap(),
        ))
    });
    exercise(
        fake,
        r#"
        const search = JSON.parse(await api.searchSessions(JSON.stringify({query: "deploy"})));
        const [hit] = search.hits;
        result.set([session === hit.sessionId, hit.titleMatch, hit.excerpt, search.truncated].join(" "));
    "#,
        |app| {
            app.wait_for("true false deploy to staging false").unwrap();
        },
    );
}

#[test]
fn layout_and_memory_edits_preserve_the_displayed_revisions() {
    let fake = Fake::commands(|request| {
        Ok(match request {
            Request::PutLayout {
                format,
                expected_revision,
                value,
            } => {
                assert_eq!(format.as_str(), "desktop.v1");
                assert_eq!(expected_revision, 3);
                assert_eq!(
                    serde_json::from_slice::<Value>(&value.0).unwrap(),
                    json!({"sidebar":false})
                );
                Response::Revision(4)
            }
            Request::DeleteLayout {
                expected_revision: 4,
            } => Response::Revision(5),
            Request::ReviseMemory { id, body } => {
                assert_eq!(json!(id), fixture()["input"]["receiptId"]);
                assert_eq!(
                    json!(body),
                    json!({"operation":fixture()["snapshot"]["data"]["head"]["id"],"expectedRevision":7,"text":"prefer notes"})
                );
                Response::Memory(serde_json::from_value(json!({
                "id":id,"class":"personal","revision":8,"tier":"owner_stated","scope":"Global",
                "text":body.text,"forgotten":false,"revisedAtMs":100,"sources":[]
            })).unwrap())
            }
            Request::WorkspaceFiles(q) => {
                assert_eq!(q.query.as_deref(), Some("a & b"));
                Response::WorkspaceFiles(wire::WorkspaceFiles {
                    files: vec!["a & b.txt".into()],
                })
            }
            _ => panic!("unexpected request"),
        })
    });
    exercise(
        fake,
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

#[test]
fn review_and_confirm_share_the_wire_fixture() {
    let fake = Fake::commands(|request| {
        Ok(match request {
            Request::ListMemories(q) => {
                assert!(q.review);
                Response::Memories(serde_json::from_value(fixture()["memoryPage"].clone()).unwrap())
            }
            Request::UndoMerge { id, body } => {
                let mut item = fixture()["memoryPage"]["memories"][0].clone();
                assert_eq!(item["id"], json!(id));
                assert_eq!(json!(body), fixture()["undoMerge"]);
                item["forgotten"] = json!(true);
                item["tier"] = json!("owner_confirmed");
                item["revision"] = json!(4);
                Response::Memory(serde_json::from_value(item).unwrap())
            }
            Request::ConfirmMemory {
                id,
                operation,
                expected_revision,
                text,
            } => {
                let mut item = fixture()["memoryPage"]["memories"][0].clone();
                assert_eq!(item["id"], json!(id));
                assert_eq!(
                    json!(wire::ConfirmMemory {
                        operation,
                        expected_revision,
                        text: text.clone()
                    }),
                    fixture()["confirmMemory"]
                );
                item["tier"] = json!("owner_confirmed");
                item["revision"] = json!(3);
                item["text"] = json!(text);
                Response::Memory(serde_json::from_value(item).unwrap())
            }
            _ => panic!("unexpected request"),
        })
    });
    exercise(
        fake,
        r#"
        const page = JSON.parse(await api.listMemories(JSON.stringify({review: true})));
        const first = page.memories[0];
        const saved = JSON.parse(await api.confirmMemory(first.id, JSON.stringify(fixture.confirmMemory)));
        const undone = JSON.parse(await api.undoMerge(saved.id, JSON.stringify(fixture.undoMerge)));
        result.set([first.scope.Project, first.tier, saved.tier, saved.text, saved.merges.length, undone.forgotten].join(" "));
    "#,
        |app| {
            app.wait_for("notes inferred owner_confirmed Use plain Markdown 1 true")
                .unwrap();
        },
    );
}

#[test]
fn magpie_probe_and_refresh_cross_the_native_boundary() {
    let fake = Fake::commands(|request| {
        match request {
            Request::ProbeMagpie(patch) => assert!(patch.clear_api_key && patch.api_key.is_none()),
            Request::RefreshModels => {}
            _ => panic!("unexpected command"),
        }
        Ok(Response::Gateway(
            serde_json::from_value(fixture()["bootstrap"]["magpie"].clone()).unwrap(),
        ))
    });
    exercise(
        fake,
        r#"
        const preview = JSON.parse(await api.probeMagpie(JSON.stringify({clearApiKey:true})));
        const live = JSON.parse(await api.refreshModels());
        result.set(preview.models[0].id + " " + live.connection);
    "#,
        |app| {
            app.wait_for("fixture/local online").unwrap();
        },
    );
}
