//! A fake `codex app-server` on an in-memory duplex, the second adapter of
//! `Launch`: tests run attempts on the real driver over it, with no process
//! behind it. Each connection the driver launches is served by the next
//! script a test queued, written as plain sequential code against `Peer`;
//! every request the driver sends is checked against the stable schema of
//! Codex 0.179.0, as the protocol tests check its types.
use super::protocol::tests::sent;
use crate::harness::drivers::agent_process::{Containment, Launch, Launched, Stop};
use anyhow::Result;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

type Script = Box<dyn FnOnce(Peer) -> BoxFuture<'static, ()> + Send>;

/// The fake; its clones share its scripts and what it saw.
#[derive(Clone)]
pub(crate) struct FakeCodex {
    /// Holds the file Codex "starts from": the driver keys what Codex said
    /// of its version by its stamp.
    _dir: Arc<tempfile::TempDir>,
    file: PathBuf,
    scripts: Arc<Mutex<VecDeque<Script>>>,
    /// The working directory of each connection, in order, and whether it
    /// was started under MiuMiu's profile.
    pub launched: Arc<Mutex<Vec<(PathBuf, bool)>>>,
}

impl FakeCodex {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("codex");
        std::fs::write(&file, "fake codex").unwrap();
        Self { _dir: Arc::new(dir), file, scripts: Arc::default(), launched: Arc::default() }
    }

    /// The file Codex starts from; rewriting it installs another Codex.
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }

    /// Serves the next connection with `script`.
    pub(crate) fn serve<F, Fut>(&self, script: F)
    where
        F: FnOnce(Peer) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.scripts.lock().unwrap().push_back(Box::new(move |peer| Box::pin(script(peer))));
    }

    /// How many connections the driver launched.
    pub(crate) fn launches(&self) -> usize {
        self.launched.lock().unwrap().len()
    }

    /// How many of them the driver started under MiuMiu's profile.
    pub(crate) fn profiled(&self) -> usize {
        self.launched.lock().unwrap().iter().filter(|(_, profiled)| *profiled).count()
    }
}

#[async_trait::async_trait]
impl Launch for FakeCodex {
    fn executable(&self) -> std::result::Result<&Path, &str> {
        Ok(&self.file)
    }

    async fn launch(&self, cwd: &Path, containment: Containment<'_>) -> Result<Launched> {
        self.launched.lock().unwrap().push((cwd.to_owned(), matches!(containment, Containment::Profile(_))));
        let script = self.scripts.lock().unwrap().pop_front().expect("the test queued a script for this connection");
        let (client, codex) = tokio::io::duplex(1 << 20);
        let (client_reads, client_writes) = tokio::io::split(client);
        let (codex_reads, codex_writes) = tokio::io::split(codex);
        let peer = Peer { reader: BufReader::new(codex_reads), writer: codex_writes, next_id: 100 };
        let served = tokio::spawn(script(peer));
        Ok(Launched { stdin: Box::new(client_writes.compat_write()), stdout: Box::new(client_reads.compat()), process: Box::new(Served(served)) })
    }
}

struct Served(tokio::task::JoinHandle<()>);

#[async_trait::async_trait]
impl Stop for Served {
    /// Waits for the script to finish, as a Codex whose stdin closed exits.
    async fn stop(self: Box<Self>) -> String {
        match tokio::time::timeout(std::time::Duration::from_secs(30), self.0).await {
            Ok(Err(panicked)) if panicked.is_panic() => std::panic::resume_unwind(panicked.into_panic()),
            _ => String::new(),
        }
    }
}

/// The stable definition each request the driver sends must fit.
fn definition(method: &str) -> &'static str {
    match method {
        "initialize" => "InitializeParams",
        "thread/start" => "v2/ThreadStartParams",
        "thread/resume" => "v2/ThreadResumeParams",
        "thread/turns/list" => "v2/ThreadTurnsListParams",
        "config/read" => "v2/ConfigReadParams",
        "mcpServerStatus/list" => "v2/ListMcpServerStatusParams",
        "turn/start" => "v2/TurnStartParams",
        "turn/interrupt" => "v2/TurnInterruptParams",
        other => panic!("the driver sent {other}, which no test expects"),
    }
}

/// Codex's side of one connection.
pub(crate) struct Peer {
    reader: BufReader<ReadHalf<tokio::io::DuplexStream>>,
    writer: WriteHalf<tokio::io::DuplexStream>,
    next_id: i64,
}

impl Peer {
    /// The next line the driver wrote; none once it closed its side.
    pub(crate) async fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line).await {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(&line).expect("the driver writes JSON lines")),
        }
    }

    /// The driver's next line, which must be the request `method`; its
    /// params fit the stable definition of the method.
    pub(crate) async fn expect(&mut self, method: &str) -> Value {
        let line = self.recv().await.unwrap_or_else(|| panic!("the driver closed before it sent {method}"));
        assert_eq!(line["method"], method, "{line}");
        if method != "initialized" {
            assert!(line["id"].is_number(), "{line}");
            sent(definition(method), &line["params"]);
        }
        line
    }

    /// Writes `line`.
    pub(crate) async fn send(&mut self, line: Value) {
        let mut frame = serde_json::to_vec(&line).unwrap();
        frame.push(b'\n');
        let _ = self.writer.write_all(&frame).await;
    }

    /// Answers the driver's `request` with `result`.
    pub(crate) async fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({"id": request["id"], "result": result})).await;
    }

    /// Refuses the driver's `request` as Codex does, with -32600.
    pub(crate) async fn refuse(&mut self, request: &Value, message: &str) {
        self.send(json!({"id": request["id"], "error": {"code": -32600, "message": message}})).await;
    }

    pub(crate) async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"method": method, "params": params, "emittedAtMs": 1})).await;
    }

    /// Asks the driver `method` and returns the driver's answer: the whole
    /// line, `result` or `error`. Notifications of no interest in between
    /// are not expected: the driver writes only requests and answers.
    pub(crate) async fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id": id, "method": method, "params": params})).await;
        let line = self.recv().await.unwrap_or_else(|| panic!("the driver closed before it answered {method}"));
        assert_eq!(line["id"], id, "{line}");
        line
    }

    /// Answers `initialize` as Codex `version` and takes `initialized`.
    pub(crate) async fn handshake(&mut self, version: &str) {
        let init = self.expect("initialize").await;
        assert_eq!(init["params"]["capabilities"]["experimentalApi"], false, "{init}");
        let agent = format!("miumiu/{version} (Mac OS 27.2.1; arm64) unknown (miumiu; 0)");
        self.reply(&init, json!({"userAgent": agent, "codexHome": "/owner/.codex", "platformFamily": "unix", "platformOs": "macos"})).await;
        self.expect("initialized").await;
    }

    /// Starts the thread `thread` for the driver's `thread/start`, the
    /// params of which it returns.
    pub(crate) async fn start_thread(&mut self, thread: &str) -> Value {
        let start = self.expect("thread/start").await;
        self.reply(&start, json!({"thread": thread_of(thread), "runtimeWorkspaceRoots": [], "activePermissionProfile": null})).await;
        start["params"].clone()
    }

    /// Answers the driver's `config/read` with an owner's config that has
    /// the MCP `servers`; its params.
    pub(crate) async fn read_config(&mut self, servers: &[&str]) -> Value {
        let read = self.expect("config/read").await;
        let configured: serde_json::Map<String, Value> = servers.iter().map(|name| (name.to_string(), json!({"command": name, "enabled": true}))).collect();
        self.reply(&read, json!({"config": {"model": "gpt-5.5", "mcp_servers": configured}, "origins": {}, "layers": null})).await;
        read["params"].clone()
    }

    /// Answers the driver's `mcpServerStatus/list` with the page `listed`,
    /// each server by its name and state, and the cursor of a page after it;
    /// its params.
    pub(crate) async fn list_servers(&mut self, listed: &[(&str, &str)], next: Option<&str>) -> Value {
        let list = self.expect("mcpServerStatus/list").await;
        let data: Vec<Value> = listed
            .iter()
            .map(|(name, state)| json!({"name": name, "runtimeStatus": state, "pluginId": null, "tools": {}, "resources": [], "resourceTemplates": [], "authStatus": "unsupported"}))
            .collect();
        self.reply(&list, json!({"data": data, "nextCursor": next})).await;
        list["params"].clone()
    }

    /// Opens the plan thread `thread` as the driver asks for one: the
    /// owner's config has `OWNER_SERVERS`, and the thread, started with
    /// them off, lists them off. The `thread/start` params.
    pub(crate) async fn start_plan_thread(&mut self, thread: &str) -> Value {
        self.read_config(&OWNER_SERVERS).await;
        let start = self.start_thread(thread).await;
        self.list_servers(&OWNER_SERVERS.map(|name| (name, "disabled")), None).await;
        start
    }

    /// Answers the driver's `turn/start` with the turn `turn`; its params.
    pub(crate) async fn start_turn(&mut self, turn: &str) -> Value {
        let start = self.expect("turn/start").await;
        self.reply(&start, json!({"turn": turn_of(turn, "inProgress", "notLoaded", vec![])})).await;
        start["params"].clone()
    }
}

/// The MCP servers the owner's Codex config has.
pub(crate) const OWNER_SERVERS: [&str; 2] = ["node_repl", "pencil"];

/// What a plan thread is started or resumed with: every MCP server of
/// `OWNER_SERVERS` off, and plugins and apps with theirs.
pub(crate) fn mcp_off() -> Value {
    json!({"mcp_servers": {"node_repl": {"enabled": false}, "pencil": {"enabled": false}}, "features": {"plugins": false, "apps": false}})
}

/// A thread as Codex reports it, with fields the driver does not read.
pub(crate) fn thread_of(id: &str) -> Value {
    json!({"id": id, "environments": [], "extra": null, "historyMode": "paginated", "preview": "", "status": {"type": "idle"}, "turns": []})
}

/// A turn as Codex reports it.
pub(crate) fn turn_of(id: &str, status: &str, view: &str, items: Vec<Value>) -> Value {
    json!({"id": id, "clientTurnId": null, "rootTurnId": id, "items": items, "itemsView": view, "status": status, "error": null})
}
