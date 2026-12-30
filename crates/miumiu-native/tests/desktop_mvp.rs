#![cfg(target_os = "macos")]
//! Run the production TSX bundle through the real NSH bindings and client.
//! The duplex peer uses the real handshake, typed requests and stream credits.
mod rpc;

use futures::{stream, StreamExt};
use miumiu_client::{self as wire, rpc::*};
use nsh_core::geometry::{size, Edges, Points};
use nsh_core::platform::{Environment, Idiom, Os};
use nsh_engine::{Bundle, EngineConfig};
use nsh_testing::Headless;
use rpc::fixture;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::broadcast;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
static TEST_SERIAL: Mutex<()> = Mutex::new(());
const SID: &str = "01940101-0000-7000-8000-000000000001";
const RECEIPT: &str = "01940101-0000-7000-8000-000000000002";
const GATE: &str = "01940101-0000-7000-8000-000000000003";
const FORK: &str = "01940101-0000-7000-8000-000000000005";

trait HeadlessExt {
    fn wait_press(&mut self, target: &str);
    fn wait_type(&mut self, target: &str, text: &str);
}
impl HeadlessExt for Headless {
    fn wait_press(&mut self, target: &str) {
        self.wait_for(target).unwrap();
        self.press(target).unwrap();
    }
    fn wait_type(&mut self, target: &str, text: &str) {
        self.wait_for(target).unwrap();
        self.type_text(target, text).unwrap();
    }
}

fn model_json(id: &str, owner: &str, name: &str, reasoning: bool) -> Value {
    json!({
        "id":id,"name":name,"owner":owner,"wire":"responses",
        "limit":{"context":128000,"output":16384,"input":null},
        "reasoning":if reasoning {vec!["high","xhigh"]} else {vec![]},
    })
}

fn compiled_desktop_bundle() -> &'static Bundle {
    static BUNDLE: OnceLock<Bundle> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../desktop/App.tsx");
        nsh_testing::compile_tsx(&entry, &[nsh_base::registry(), miumiu_native::registry()])
            .expect("compile desktop/App.tsx bundle")
    })
}
type Shared = Arc<Mutex<Peer>>;

struct Peer {
    bootstrap: Value,
    settings: Value,
    setup: bool,
    inbox: Value,
    watch: Value,
    inbox_tx: broadcast::Sender<Value>,
    watch_tx: broadcast::Sender<Value>,
    watch_queries: Vec<Option<wire::Cursor>>,
    requests: Vec<(String, Value)>,
    memory: Vec<Value>,
    layout: Option<Value>,
}

impl Peer {
    fn new(root: &str) -> Self {
        let sample = fixture();
        let mut bootstrap = sample["bootstrap"].clone();
        let mut watch = sample["snapshot"].clone();
        watch["data"]["head"]["workspaceRoot"] = json!(root);
        let head = &watch["data"]["head"];
        let row = json!({
            "head":head, "root":SID, "title":"Welcome chat", "mode":head["ceiling"],
            "through":3,"lastTurn":1,"state":"running","queued":0,"lastActivityMs":7,
            "expiredAtMs":null,"recoveryBlocked":false
        });
        let route = json!({"model":"fixture","reasoningEffort":"high"});
        bootstrap["sessions"] = json!([row]);
        bootstrap["chatRoute"] = route.clone();
        bootstrap["dataRoot"] = json!(root);
        bootstrap["features"] = json!(["workspace/read", "knowledge/memory"]);
        bootstrap["workspaceRoot"] = json!(root);
        bootstrap["magpie"]["models"] = json!([
            model_json("fixture", "openai", "Offline", true),
            model_json("second", "openai", "Other model", false)
        ]);
        let settings = json!({
            "appearance":"system","language":"system","workspaceRoot":root,
            "chatRoute":route,"magpie":{"baseUrl":null,"apiKeyMasked":null},"dataRoot":root
        });
        let memory = vec![json!({
            "id":RECEIPT,"class":"personal","tier":"owner_stated","scope":"Global","revision":7,
            "text":"Paris","forgotten":false,"sources":[],"revisedAtMs":1000
        })];
        Self {
            bootstrap,
            settings,
            watch,
            memory,
            setup: false,
            inbox: sample["inbox"].clone(),
            inbox_tx: broadcast::channel(16).0,
            watch_tx: broadcast::channel(16).0,
            watch_queries: Vec::new(),
            requests: vec![],
            layout: None,
        }
    }

    fn record(&mut self, name: &str, body: Value) {
        self.requests.push((name.into(), body));
    }

    fn invalidate(&mut self, key: &str) {
        let mut delta = self.inbox.clone();
        let next = delta["cursor"].as_u64().unwrap() + 1;
        delta["previous"] = delta["cursor"].clone();
        delta["cursor"] = json!(next);
        delta["data"]["hints"][key] = json!(next);
        delta["data"]["gates"] = json!([]);
        self.inbox["cursor"] = json!(next);
        self.inbox["data"]["hints"] = delta["data"]["hints"].clone();
        let _ = self.inbox_tx.send(delta);
    }

    fn stopped(&mut self) {
        self.bootstrap["sessions"][0]["state"] = json!({"ended":"completed"});
        self.invalidate("sessions");
    }
}

fn routes(peer: Shared) -> rpc::Fake {
    let state = peer.clone();
    let mut fake = rpc::Fake::commands(move |request| state.lock().unwrap().dispatch(request));
    if peer.lock().unwrap().setup {
        fake.phase = CorePhase::Setup {
            reason: "setup".into(),
        };
    }
    fake.watches(move |topic| {
        let mut p = peer.lock().unwrap();
        let (start, rx) = match topic {
            StreamTopic::InboxWatch { .. } => (p.inbox.clone(), p.inbox_tx.subscribe()),
            StreamTopic::SessionWatch { session_id, from } => {
                p.watch_queries.push(from);
                let mut start = p.watch.clone();
                if session_id.to_string() == FORK {
                    let branch = &p.bootstrap["sessions"][1];
                    start["data"]["head"] = branch["head"].clone();
                    start["cursor"] = branch["through"].clone();
                    start["data"]["entries"]
                        .as_array_mut()
                        .unwrap()
                        .truncate(branch["through"].as_u64().unwrap() as usize);
                    start["data"]["draft"] = Value::Null;
                }
                (start, p.watch_tx.subscribe())
            }
        };
        let live = stream::unfold(rx, |mut rx| async move {
            let frame = rx.recv().await.ok()?;
            Some((frame, rx))
        });
        stream::iter([start]).chain(live).map(rpc::event).boxed()
    })
}

fn decode<T: serde::de::DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).unwrap()
}

impl Peer {
    fn dispatch(&mut self, request: Request) -> Reply<Response> {
        use base64::Engine;
        Ok(match request {
            Request::SetupStatus => Response::SetupStatus(SetupStatus {
                data_root: self.bootstrap["dataRoot"].as_str().unwrap().into(),
                needs_setup: self.setup,
                language: Language::System,
                appearance: "system".into(),
            }),
            Request::ProbeMagpie(_) | Request::RefreshModels => {
                Response::Gateway(decode(&self.bootstrap["magpie"]))
            }
            Request::ApplySetup(body) => {
                self.record("setup", json!(body));
                self.setup = false;
                Response::Setup(wire::SetupResponse {
                    saved: true,
                    restart_required: false,
                })
            }
            Request::Bootstrap => {
                Response::Bootstrap(Box::new(convert::bootstrap(decode(&self.bootstrap))))
            }
            Request::GetSettings => Response::Settings(convert::settings(decode(&self.settings))?),
            Request::UpdateSettings(patch) => {
                let body = json!(convert::patch(patch)?);
                for (k, v) in body.as_object().unwrap() {
                    self.settings[k] = v.clone();
                }
                self.record("settings", body);
                Response::SettingsUpdated {
                    saved: true,
                    settings: convert::settings(decode(&self.settings))?,
                    restart_required: false,
                }
            }
            Request::ListSessions => Response::Sessions(
                decode::<Vec<wire::Session>>(&self.bootstrap["sessions"])
                    .into_iter()
                    .map(convert::session)
                    .collect(),
            ),
            Request::SearchSessions(q) => {
                self.record("search", json!(q));
                Response::SessionSearch(decode(&fixture()["sessionSearch"]))
            }
            Request::OpenSession(body) => self.open(json!(convert::open(body))),
            Request::SessionCapabilities { session_id } => {
                assert!(self.bootstrap["sessions"].as_array().unwrap().iter()
                    .any(|s| s["head"]["id"] == json!(session_id)));
                Response::SessionCapabilities(decode(&fixture()["capabilities"]))
            }
            Request::GetSession { session_id } => {
                let row = self.bootstrap["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|s| s["head"]["id"] == json!(session_id))
                    .unwrap();
                Response::Session(convert::session(decode(row)))
            }
            Request::ReadSessionBlob { session_id, key } => {
                self.record("blob", json!([session_id, key]));
                Response::Blob(
                    base64::engine::general_purpose::STANDARD
                        .decode(PNG)
                        .unwrap(),
                )
            }
            Request::SubmitGate { id, command } => {
                self.gate(id.to_string(), rpc::answer(command))?
            }
            Request::ChangeMode { mode, .. } => {
                self.bootstrap["sessions"][0]["mode"]["interaction"] = json!(mode.interaction);
                self.record("mode", json!(mode));
                Response::ModeChange(ModeChange::Applied)
            }
            Request::SetAgentOption {
                session_id,
                option,
                value,
            } => {
                self.record(
                    "agentOption",
                    json!({"sessionId":session_id,"option":option,"value":value}),
                );
                Response::Unit
            }
            Request::StopTurn { session_id } => {
                self.record("stop", json!(session_id));
                self.stopped();
                Response::Unit
            }
            Request::SendInput { input, .. } => {
                self.bootstrap["sessions"][0]["pending"] = json!([input.receipt_id]);
                self.record("input", rpc::input(input));
                Response::Receipt(Receipt::Pending)
            }
            Request::WithdrawInput { receipt_id, .. } => {
                self.record("withdraw", json!({"receiptId":receipt_id}));
                self.bootstrap["sessions"][0]["pending"] = json!([]);
                Response::Unit
            }
            Request::ListProjects => Response::Projects(
                decode::<Vec<wire::Project>>(&self.bootstrap["projects"])
                    .into_iter()
                    .map(convert::project)
                    .collect(),
            ),
            Request::CreateProject(body) => {
                let project = json!({"id":"trip","name":body.name,"revision":1,"createdAtTs":7,"updatedAtTs":7});
                self.bootstrap["projects"] = json!([project]);
                Response::Project(convert::project(decode(&project)))
            }
            Request::WorkspaceFiles(q) => {
                let files = ["notes.md", "guide.pdf"]
                    .into_iter()
                    .filter(|f| f.contains(q.query.as_deref().unwrap_or("")))
                    .map(String::from)
                    .collect();
                Response::WorkspaceFiles(wire::WorkspaceFiles { files })
            }
            Request::ListMemories(q) => {
                let memories: Vec<_> = self
                    .memory
                    .iter()
                    .filter(|m| {
                        !q.review || matches!(m["tier"].as_str(), Some("observed" | "inferred"))
                    })
                    .filter(|m| {
                        q.class
                            .as_ref()
                            .is_none_or(|class| m["class"] == json!(class))
                    })
                    .collect();
                Response::Memories(decode(
                    &json!({"memories":memories,"next":null,"distillation":{"active":{"lastSuccessMs":null,"failure":null}}}),
                ))
            }
            Request::ForgetMemory { body, .. } => {
                self.record("forget", json!(body));
                Response::Memory(decode(&self.memory.remove(0)))
            }
            Request::ReadLayout => {
                let layout: wire::DesktopLayout = decode(
                    self.layout
                        .as_ref()
                        .ok_or_else(|| RpcError::NotFound("layout absent".into()))?,
                );
                Response::Layout {
                    format: layout.format,
                    revision: layout.revision,
                    value: convert::json(&layout.value)?,
                }
            }
            Request::PutLayout {
                format,
                expected_revision,
                value,
            } => {
                self.record("layout",json!({"format":format,"expectedRevision":expected_revision,"value":serde_json::from_slice::<Value>(&value.0).unwrap()}));
                Response::Revision(8)
            }
            _ => panic!("unexpected desktop command"),
        })
    }

    fn open(&mut self, body: Value) -> Response {
        let mut fork = self.bootstrap["sessions"][0].clone();
        fork["head"]["id"] = json!(FORK);
        fork["head"]["forkedFrom"] = body["fork"].clone();
        if body["fork"].is_object() && body["fork"]["at"].is_null() {
            fork["head"]["forkedFrom"]["at"] = json!(0);
        }
        if !body["options"].is_null() {
            fork["head"]["projectId"] = body["options"]["projectId"].clone();
            fork["head"]["memory"] = json!(body["options"]["memory"] != "off");
            let agent = &body["options"]["agent"];
            fork["head"]["route"] = match agent["kind"].as_str() {
                Some("external") => {
                    fork["head"]["agent"] = agent["profile"].clone();
                    Value::Null
                }
                Some("pinned") => json!({"binding":"pinned", "model":agent["model"], "reasoningEffort":agent["reasoningEffort"]}),
                _ => {
                    let mut route = self.bootstrap["chatRoute"].clone();
                    route["binding"] = json!("default");
                    route
                }
            };
        }
        fork["through"] = json!(body["fork"]["at"].as_u64().unwrap_or(0));
        if fork["through"] == 0 {
            fork["lastTurn"] = json!(0);
            fork["state"] = Value::Null;
        }
        fork["root"] = json!(FORK);
        fork["title"] = json!("Branch");
        self.record("open", body);
        self.bootstrap["sessions"] = json!([self.bootstrap["sessions"][0], fork]);
        Response::SessionOpened(FORK.parse().unwrap())
    }
    fn gate(&mut self, id: String, body: Value) -> Reply<Response> {
        self.record(&id, body.clone());
        let mut gate = self.inbox["data"]["gates"][0].clone();
        if body["kind"] == "answer" && body["revision"] != gate["revision"] {
            return Err(RpcError::Conflict {
                message: "stale".into(),
                revision: gate["revision"].as_u64(),
            });
        }
        gate["closed"] = json!(true);
        let mut frame = self.inbox.clone();
        frame["previous"] = frame["cursor"].clone();
        frame["cursor"] = json!(frame["cursor"].as_u64().unwrap() + 1);
        frame["data"]["gates"] = json!([gate]);
        self.inbox["cursor"] = frame["cursor"].clone();
        self.inbox["data"]["gates"] = json!([]);
        self.inbox_tx.send(frame).unwrap();
        let delta = fixture()["delta"].clone();
        self.watch["data"]["entries"]
            .as_array_mut()
            .unwrap()
            .extend_from_slice(delta["data"]["entries"].as_array().unwrap());
        self.watch["cursor"] = delta["cursor"].clone();
        self.bootstrap["sessions"][0]["through"] = delta["cursor"].clone();
        self.watch_tx.send(delta).unwrap();
        self.stopped();
        Ok(Response::Unit)
    }
}

fn run(configure: impl FnOnce(&mut Peer), check: impl FnOnce(&mut Headless, Shared)) {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut peer = None;
    let (_temp, _runtime) = rpc::serve(|paths| {
        let mut data = Peer::new(&paths.root);
        configure(&mut data);
        std::fs::write(Path::new(&paths.root).join("note.txt"), "hi").unwrap();
        let shared = Arc::new(Mutex::new(data));
        peer = Some(shared.clone());
        routes(shared)
    });
    let mut env = Environment::default();
    env.os = Os::MacOs;
    env.idiom = Idiom::Desktop;
    env.file_requests = true;
    env.window = size(Points(1280.0), Points(800.0));
    env.title_bar = Edges {
        top: Points(44.0),
        right: Points(0.0),
        bottom: Points(0.0),
        left: Points(78.0),
    };

    let config = EngineConfig {
        viewport: size(Points(1280.0), Points(800.0)),
        environment: env,
        ui_sets: vec![nsh_base::registry(), miumiu_native::registry()],
        ..EngineConfig::new(compiled_desktop_bundle().clone())
    };
    // The peer starts with a running turn. Keep system power changes in the
    // native guard test and let the headless effect have no cleanup.
    config.host.fake_module_export(
        "miumiu/native",
        "MiuMiuNative.keepAwake",
        nsh_core::host_channel::ModuleFake::Value(Value::Null),
    );
    let mut app = Headless::start(config).unwrap();
    check(&mut app, peer.unwrap());
    drop(app);
    miumiu_native::reset_host();
}

#[test]
fn fixture_stream_delivers_preview_gate_answer_tool_result_and_exact_fork() {
    run(
        |_| {},
        |app, peer| {
            app.wait_for("Write a note").unwrap();
            app.wait_for(&format!("id:approval-action-{GATE}")).unwrap();
            let mut preview = fixture()["snapshot"].clone();
            preview["previous"] = json!(3);
            preview["data"] =
                json!({"head":null,"entries":[],"draft":{"turn":1,"text":"Preview only"}});
            peer.lock().unwrap().watch_tx.send(preview).unwrap();
            app.wait_for("Preview only").unwrap();
            app.wait_press(&format!("id:approval-accept-{GATE}"));
            app.wait_for("Done").unwrap();
            app.wait_for_gone("id:attention-inbox", Duration::from_secs(3))
                .unwrap();
            assert!(!app.screen().shows("Preview only"));
            app.wait_press("id:worked-toggle-1");
            app.wait_for("write").unwrap();
            app.wait_press("id:artifact-file-1-0");
            app.wait_until("file opened", Duration::from_secs(3), |s| {
                !s.file_requests().is_empty()
            })
            .unwrap();
            app.wait_press("id:copy-assistant-1");
            app.wait_until("copied", Duration::from_secs(3), |s| {
                s.clipboard() == Some("Done")
            })
            .unwrap();
            app.wait_press("id:fork-turn-1");
            app.wait_for("Branch").unwrap();
            app.wait_for("id:branch-origin-banner").unwrap();
            app.wait_for("Done").unwrap();
            let p = peer.lock().unwrap();
            assert_eq!(p.requests[0], (GATE.into(), fixture()["answer"].clone()));
            assert_eq!(p.requests[1].1["fork"], json!({"session":SID,"at":8}));
            assert_eq!(p.requests[1].1["options"], Value::Null);
        },
    );
}

#[test]
fn a_cursor_gap_reopens_without_a_cursor_and_replaces_history_and_draft() {
    run(
        |p| p.watch["data"]["draft"] = json!({"turn":1, "text":"Old preview"}),
        |app, peer| {
            app.wait_for("Write a note").unwrap();
            app.wait_for("Old preview").unwrap();
            {
                let mut p = peer.lock().unwrap();
                p.watch["data"]["entries"][0]["parts"][0]["text"] = json!("Restored note");
                p.watch["data"]["draft"] = Value::Null;
                let mut gap = fixture()["delta"].clone();
                gap["previous"] = json!(4);
                p.watch_tx.send(gap).unwrap();
            }
            app.wait_for("Restored note").unwrap();
            assert!(!app.screen().shows("Write a note"));
            assert!(!app.screen().shows("Old preview"));
            assert!(!app.screen().shows("Done"));
            assert_eq!(peer.lock().unwrap().watch_queries, [None, None]);
        },
    );
}

#[test]
fn decline_with_reason_submits_owner_text() {
    run(
        |_| {},
        |app, peer| {
            app.wait_press(&format!("id:approval-declineWithReason-{GATE}"));
            app.wait_type(&format!("id:decline-reason-{GATE}"), "  Read only  ");
            app.wait_press(&format!("id:decline-reason-send-{GATE}"));
            app.wait_for_gone("id:attention-inbox", Duration::from_secs(3))
                .unwrap();
            let p = peer.lock().unwrap();
            assert_eq!(p.requests[0].0, GATE);
            assert_eq!(p.requests[0].1["answer"]["declineWithReason"], "Read only");
        },
    );
}

#[test]
fn gate_conflict_refreshes_the_inbox_without_replaying_the_answer() {
    run(
        |_| {},
        |app, peer| {
            app.wait_for(&format!("id:approval-action-{GATE}")).unwrap();
            {
                let mut p = peer.lock().unwrap();
                let gate = &mut p.inbox["data"]["gates"][0];
                gate["revision"] = json!(3);
                gate["ask"]["request"]["action"] = json!("revised_write");
            }
            app.wait_press(&format!("id:approval-accept-{GATE}"));
            app.wait_for("revised_write").unwrap();
            app.wait_press(&format!("id:approval-decline-{GATE}"));
            app.wait_for_gone("id:attention-inbox", Duration::from_secs(3))
                .unwrap();
            let p = peer.lock().unwrap();
            assert_eq!(p.requests.len(), 2);
            assert_eq!(p.requests[0].1["revision"], 1);
            assert_eq!(p.requests[1].1["revision"], 3);
            assert_eq!(p.requests[1].1["answer"], "decline");
        },
    );
}

#[test]
fn stop_mode_queue_and_withdraw_use_the_visible_session_and_receipt() {
    run(
        |_| {},
        |app, peer| {
            app.wait_for(&format!("id:approval-action-{GATE}")).unwrap();
            app.wait_press("id:stop-btn");
            app.wait_for("id:send-btn").unwrap();
            app.wait_press("id:mode-picker-btn");
            app.wait_press("id:mode-plan-toggle");
            app.wait_for("Plan · Approval required").unwrap();
            app.wait_press("id:mode-picker-btn");
            app.wait_type("id:composer-input", "For later");
            app.wait_press("id:send-btn");
            app.wait_press("id:queued-input-withdraw");
            app.wait_for("For later").unwrap();
            let p = peer.lock().unwrap();
            assert_eq!(p.requests[0], ("stop".into(), json!(SID)));
            assert_eq!(p.requests[1].1["interaction"], "plan");
            let input = &p.requests[2].1;
            assert_eq!(input["parts"][0]["text"], "For later");
            assert_eq!(input["whenBusy"], "queue");
            assert_eq!(
                p.requests[3],
                ("withdraw".into(), json!({"receiptId":input["receiptId"]}))
            );
        },
    );
}

#[test]
fn changes_from_another_client_update_layout_expiry_and_removal() {
    run(
        |_| {},
        |app, peer| {
            app.wait_for(&format!("id:approval-action-{GATE}")).unwrap();
            {
                let mut p = peer.lock().unwrap();
                p.layout = Some(json!({"format":"miumiu.desktop.layout.v1","revision":7,
                "value":{"dock":{"center":{"type":"tabs","panels":["chat"]}}}}));
                p.invalidate("ui");
            }
            app.wait_press("id:sidebar-expand-btn");
            app.wait_until("edit after remote layout", Duration::from_secs(4), |_| {
                peer.lock()
                    .unwrap()
                    .requests
                    .iter()
                    .any(|(k, v)| k == "layout" && v["expectedRevision"] == 7)
            })
            .unwrap();
            {
                let mut p = peer.lock().unwrap();
                p.bootstrap["sessions"][0]["expiredAtMs"] = json!(123);
                p.invalidate("sessions");
            }
            app.wait_for("id:expired-session-placeholder").unwrap();
            assert!(!app.screen().shows("Write a note"));
            {
                let mut p = peer.lock().unwrap();
                p.bootstrap["sessions"] = json!([]);
                p.invalidate("sessions");
            }
            app.wait_for("How can MiuMiu help?").unwrap();
            assert!(!app.screen().shows("Welcome chat"));
        },
    );
}

#[test]
fn sidebar_search_crosses_the_native_boundary() {
    run(
        |_| {},
        |app, peer| {
            app.wait_type("id:sidebar-search", "deploy");
            app.wait_for(&format!("id:search-excerpt-{SID}")).unwrap();
            assert!(peer.lock().unwrap().requests.iter().any(|(kind, body)| {
                kind == "search" && body == &json!({"query": "deploy", "limit": 20})
            }));
            app.wait_press("id:sidebar-search-clear");
            app.wait_for("id:new-project-btn").unwrap();
        },
    );
}

#[test]
fn setup_create_project_change_model_and_filter_workspace_through_native_bindings() {
    run(
        |p| p.setup = true,
        |app, peer| {
            app.wait_type("id:onboarding-apikey-input", "offline");
            app.wait_press("id:onboarding-refresh");
            app.wait_press("id:onboarding-model-fixture");
            app.wait_press("id:onboarding-submit-btn");
            app.wait_for(&format!("id:approval-action-{GATE}")).unwrap();
            app.wait_press("id:new-project-btn");
            app.wait_type("id:project-name-input", "Trip");
            app.wait_press("id:project-save-btn");
            app.wait_press("id:project-new-chat-trip");
            app.wait_for("id:active-project-caption").unwrap();
            app.wait_press("id:model-picker-btn");
            app.wait_press("id:model-option-second");
            app.wait_for("Other model").unwrap();
            app.wait_press("id:inspector-toggle-btn");
            app.wait_for("notes.md").unwrap();
            app.wait_press("id:inspector-capabilities-details");
            app.wait_for("Workspace instructions").unwrap();
            app.wait_for("AGENTS.md · Loaded").unwrap();
            app.wait_for("sub/AGENTS.md · Skipped (access denied)").unwrap();
            app.wait_for("read_file · Callable").unwrap();
            app.wait_type("id:inspector-file-search", "pdf");
            app.wait_for_gone("notes.md", Duration::from_secs(3))
                .unwrap();
            assert!(app.screen().shows("guide.pdf"));
            let p = peer.lock().unwrap();
            assert!(!p.setup);
            assert_eq!(p.requests[0].1["addCuaMcp"], false);
            assert_eq!(p.requests[1].1["options"]["projectId"], "trip");
            assert_eq!(p.requests[2].0, "open");
            let agent = &p.requests[2].1["options"]["agent"];
            assert_eq!(agent["kind"], "pinned");
            assert_eq!(agent["model"], "second");
        },
    );
}

#[test]
fn incognito_branch_crosses_the_native_boundary() {
    run(
        |_| {},
        |app, peer| {
            app.wait_press("id:memory-picker-btn");
            app.wait_press("id:memory-option-off");
            app.wait_for("id:branch-origin-change-memory").unwrap();
            app.wait_for(&format!("id:session-incognito-{FORK}")).unwrap();
            let p = peer.lock().unwrap();
            assert_eq!(p.requests[0].0, "open");
            assert_eq!(p.requests[0].1["fork"], json!({"session":SID,"at":null}));
            assert_eq!(p.requests[0].1["options"]["memory"], "off");
        },
    );
}

#[test]
fn memory_revision_language_and_theme_cross_the_native_boundary() {
    run(
        |_| {},
        |app, peer| {
            app.wait_for(&format!("id:approval-action-{GATE}")).unwrap();
            app.wait_press("id:memories-btn");
            app.wait_for("Paris").unwrap();
            app.wait_press(&format!("id:memory-forget-btn-{RECEIPT}"));
            app.wait_for_gone("Paris", Duration::from_secs(3)).unwrap();
            app.wait_press("id:settings-btn");
            app.wait_press("id:language-zh");
            app.wait_for("外观").unwrap();
            app.wait_press("id:appearance-dark");
            app.wait_until("saved appearance", Duration::from_secs(3), |_| {
                peer.lock().unwrap().settings["appearance"] == "dark"
            })
            .unwrap();
            let p = peer.lock().unwrap();
            assert_eq!(p.requests[0].1["expectedRevision"], 7);
            assert_eq!(p.settings["language"], "zh");
        },
    );
}

#[test]
fn picking_a_screenshot_outside_the_workspace_freezes_only_selected_bytes() {
    run(
        |_| {},
        |app, peer| {
            app.wait_press("id:stop-btn");
            let desktop = tempfile::tempdir().unwrap();
            let screenshot = desktop.path().join("screenshot.png");
            use base64::Engine;
            std::fs::write(
                &screenshot,
                base64::engine::general_purpose::STANDARD
                    .decode(PNG)
                    .unwrap(),
            )
            .unwrap();
            app.on_open_dialog(vec![screenshot.clone()]).unwrap();
            app.wait_press("id:attach-btn");
            app.wait_for("id:pending-attachment-screenshot.png")
                .unwrap();
            std::fs::write(&screenshot, "replacement").unwrap();
            app.wait_press("id:send-btn");
            app.wait_for("id:queued-input-withdraw").unwrap();
            let p = peer.lock().unwrap();
            let input = &p
                .requests
                .iter()
                .find(|(name, _)| name == "input")
                .unwrap()
                .1;
            assert_eq!(input["parts"], json!([{"kind":"image","base64":PNG}]));
        },
    );
}

#[test]
fn sent_images_use_the_session_blob_and_show_a_localized_decode_failure() {
    let blob = "ab".repeat(32);
    run(
        |p| {
            p.watch["data"]["entries"][0]["parts"] = json!([
                {"kind":"media","mime":"image/png","blob":blob}
            ]);
        },
        |app, peer| {
            app.wait_for(&format!("id:sent-image-{blob}")).unwrap();
            assert_eq!(
                peer.lock().unwrap().requests,
                [("blob".into(), json!([SID, blob]))]
            );
            // Headless only fails the exact source named here. This also
            // checks the MIME type and bytes mounted on the image view.
            let source = nsh_core::ImageSource {
                uri: format!("data:image/png;base64,{PNG}").into(),
                ..Default::default()
            }
            .inline();
            app.fail_images(&source.uri).unwrap();
            app.wait_for("Image preview unavailable.").unwrap();
            assert!(app.screen().file_requests().is_empty());
        },
    );
}
