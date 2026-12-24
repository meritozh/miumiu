//! The Codex driver through its public entry, `HarnessDriver`, against a
//! fake app-server on an in-memory duplex (`peer`).
use super::{
    peer::{mcp_off, turn_of, FakeCodex, Peer, OWNER_SERVERS},
    CodexDriver,
};
use crate::harness::{
    disclosure::Package,
    driver::{DriverEvent, DriverInput, DriverOutcome, DriverTurn, HarnessDriver, Probe, ProbeTarget, Verdict},
    ledger::{AttemptKey, AttemptPhase, AttemptRecord, AttemptScope},
    permission::Reach,
    RoutingDecision,
};
use crate::tools::{
    confinement::ProcessPolicy,
    sandbox::{ProtectedPath, Protection, Sandbox},
};
use miumiu_contracts::{
    harness::NativeBinding,
    permission::{EffectiveMode, InteractionMode, RuntimeMode},
};
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const ASKED: &str = "{\"task\":\"look at the code\"}";
const ATTEMPT: &str = "attempt-1";
const THREAD: &str = "thread-1";
const TURN: &str = "turn-1";
/// Every capability a call may grant.
const ALL: Reach = Reach { write: true, shell: true, web: true };

fn planned() -> EffectiveMode {
    EffectiveMode { runtime: RuntimeMode::AutoAcceptEdits, interaction: InteractionMode::Plan, requested: None, fallback: false }
}

fn at(runtime: RuntimeMode) -> EffectiveMode {
    EffectiveMode { runtime, interaction: InteractionMode::Default, requested: Some(runtime), fallback: false }
}

/// When the test stops the attempt it runs.
#[derive(Clone, Copy, PartialEq)]
enum Stopping {
    Never,
    OnceAccepted,
}

/// How the test runs one attempt.
struct Run {
    mode: EffectiveMode,
    reach: Reach,
    resume: Option<NativeBinding>,
    stopping: Stopping,
    /// What the host answers each request put to the owner, in order.
    verdicts: Vec<Verdict>,
}

impl Run {
    fn at(mode: EffectiveMode) -> Self {
        Self { mode, reach: ALL, resume: None, stopping: Stopping::Never, verdicts: Vec::new() }
    }
}

/// The driver over a fake Codex, in a workspace of its own; `secrets` is a
/// protected directory beside it.
struct Rig {
    driver: CodexDriver,
    codex: FakeCodex,
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    secrets: PathBuf,
}

impl Rig {
    fn new() -> Self {
        Self::with(ProcessPolicy::default())
    }

    /// The rig on a host whose process confinement is `processes`.
    fn with(processes: ProcessPolicy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (workspace, secrets) = (root.join("workspace"), root.join("secrets"));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&secrets).unwrap();
        let protected = [ProtectedPath::new(&secrets, Protection::Credential)];
        let sandbox = Sandbox::protecting(workspace.clone(), Default::default(), &protected, &[], processes).unwrap();
        let codex = FakeCodex::new();
        let driver = CodexDriver::new(Box::new(codex.clone()), sandbox);
        Self { driver, codex, _dir: dir, workspace, secrets }
    }

    async fn probe(&self, is_work: bool, mode: EffectiveMode, pinned: Option<&str>) -> Probe {
        self.driver.probe(&ProbeTarget { profile: None, workspace: Some(&self.workspace), is_work, mode, pinned_checkout: pinned }).await
    }

    /// The revision an attempt in the rig's workspace is bound to.
    fn revision(&self) -> String {
        self.driver.revision(&self.workspace)
    }

    /// The binding of the attempt to `thread`.
    fn binding(&self, thread: &str) -> NativeBinding {
        NativeBinding { native_thread_id: thread.into(), turn_id: ATTEMPT.into(), profile_rev: self.revision(), storage_id: String::new() }
    }

    /// Runs one attempt as `run` says, as routing would dispatch it; how it
    /// ended and what it reported, in order.
    async fn run(&self, run: Run) -> (DriverOutcome, Vec<String>) {
        let key = AttemptKey { run_id: "run".into(), attempt_id: ATTEMPT.into(), fence: 1 };
        let decision = RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected: Some("codex".into()),
            reason: "fixed".into(),
            candidates: Vec::new(),
            workspace: Some(self.workspace.clone()),
            profile_rev: Some(self.revision()),
        };
        let package = Package { prompt: ASKED.into(), sources: Vec::new(), epoch: 0 };
        let (events, mut reported) = mpsc::channel(64);
        let stop = CancellationToken::new();
        let input = DriverInput::Disclosed { package: &package, resume: run.resume, reach: run.reach };
        let turn = DriverTurn { key: &key, decision: &decision, input, stop: stop.clone(), events, mode: run.mode };
        let (stopping, mut verdicts) = (run.stopping, run.verdicts.into_iter());
        let watch = async {
            let mut seen = Vec::new();
            while let Some(event) = reported.recv().await {
                seen.push(match event {
                    DriverEvent::Accepted { binding } => {
                        if stopping == Stopping::OnceAccepted {
                            stop.cancel();
                        }
                        format!("accepted {} as {}", binding.native_thread_id, binding.turn_id)
                    }
                    DriverEvent::Draft { text } => format!("draft {text}"),
                    DriverEvent::Usage { input_tokens, output_tokens } => format!("usage {input_tokens}/{output_tokens}"),
                    DriverEvent::Decided { id, allowed, description } => format!("{} {id}: {description}", if allowed { "allowed" } else { "refused" }),
                    DriverEvent::Approval { request, answer } => {
                        let line = format!("asked {:?} {} subject {}", request.kind, request.description, request.subject);
                        let verdict = verdicts.next().unwrap_or_else(|| panic!("no verdict for {line}"));
                        let _ = answer.send(verdict);
                        line
                    }
                    other => panic!("Codex reported no such event: {}", match other {
                        DriverEvent::Evidence { .. } => "evidence",
                        DriverEvent::Activity { .. } => "activity",
                        DriverEvent::ContextUsage { .. } => "context usage",
                        _ => "widened",
                    }),
                });
            }
            seen
        };
        let (outcome, seen) = tokio::time::timeout(std::time::Duration::from_secs(60), async { tokio::join!(self.driver.run(turn), watch) })
            .await
            .expect("the attempt ends");
        (outcome.unwrap(), seen)
    }
}

/// An agent message that is the turn's answer.
fn answer_item(id: &str, text: &str) -> Value {
    json!({"type": "agentMessage", "id": id, "text": text, "phase": "final_answer", "memoryCitation": null})
}

/// The message that opened a turn, carrying the client's id for it.
fn opening(client: &str) -> Value {
    json!({"type": "userMessage", "id": format!("user-{client}"), "clientId": client, "content": [{"type": "text", "text": ASKED, "text_elements": []}]})
}

fn of_turn(mut params: Value) -> Value {
    params["threadId"] = json!(THREAD);
    params["turnId"] = json!(TURN);
    params
}

/// Completes the turn: its last message `answer`, then `turn/completed`.
async fn complete(peer: &mut Peer, answer: &str) {
    peer.notify("item/completed", of_turn(json!({"item": answer_item("answer-1", answer)}))).await;
    peer.notify("turn/completed", json!({"threadId": THREAD, "turn": turn_of(TURN, "completed", "notLoaded", vec![])})).await;
}

/// Reads what the driver still writes until it closes its side.
async fn drain(peer: &mut Peer) -> Vec<Value> {
    let mut rest = Vec::new();
    while let Some(line) = peer.recv().await {
        rest.push(line);
    }
    rest
}

fn reason(outcome: &DriverOutcome) -> &str {
    match outcome {
        DriverOutcome::NotStarted { reason } | DriverOutcome::Failed { reason } | DriverOutcome::NeedsReconciliation { reason } => reason,
        other => panic!("no reason in {other:?}"),
    }
}

/// Each mode MiuMiu runs Codex in becomes the permissions of the thread and
/// of every turn (design §3.6): plan reads only and never asks,
/// approval-required asks before what Codex does not trust, auto-accept-edits
/// writes in the workspace and asks for more, auto has Codex's reviewer
/// answer that, full access never asks. Only a plan thread has the owner's
/// MCP servers off (design §6.10); every other keeps them. The turn is started in the
/// workspace with the disclosed package, as the attempt's message; what
/// Codex streams before it answered `turn/start` still reaches the preview,
/// the tokens are the sum of each call's `last`, and the answer is the
/// final agent message, bound to the thread and the attempt.
#[tokio::test]
async fn a_turn_runs_with_its_modes_permissions_and_answers() {
    let rows: [(EffectiveMode, Value); 5] = [
        (planned(), json!({"approvalPolicy": "never", "approvalsReviewer": "user", "sandboxPolicy": {"type": "readOnly", "networkAccess": false}})),
        (at(RuntimeMode::ApprovalRequired), json!({"approvalPolicy": "untrusted", "approvalsReviewer": "user", "sandboxPolicy": {"type": "readOnly", "networkAccess": false}})),
        (at(RuntimeMode::AutoAcceptEdits), json!({"approvalPolicy": "on-request", "approvalsReviewer": "user", "sandboxPolicy": {"type": "workspaceWrite", "writableRoots": ["WS"], "networkAccess": false}})),
        (at(RuntimeMode::Auto), json!({"approvalPolicy": "on-request", "approvalsReviewer": "auto_review", "sandboxPolicy": {"type": "workspaceWrite", "writableRoots": ["WS"], "networkAccess": false}})),
        (at(RuntimeMode::FullAccess), json!({"approvalPolicy": "never", "approvalsReviewer": "user", "sandboxPolicy": {"type": "dangerFullAccess"}})),
    ];
    for (mode, policy) in rows {
        let rig = Rig::new();
        let workspace = rig.workspace.display().to_string();
        let policy: Value = serde_json::from_str(&policy.to_string().replace("WS", &workspace)).unwrap();
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        let plan = mode.interaction == InteractionMode::Plan;
        rig.codex.serve(move |mut peer| async move {
            peer.handshake("0.179.0").await;
            let thread = match plan {
                true => peer.start_plan_thread(THREAD).await,
                false => peer.start_thread(THREAD).await,
            };
            let start = peer.expect("turn/start").await;
            peer.notify("remoteControl/status/changed", json!({"status": "disabled"})).await;
            peer.notify("item/agentMessage/delta", of_turn(json!({"itemId": "answer-1", "delta": "the code "}))).await;
            peer.reply(&start, json!({"turn": turn_of(TURN, "inProgress", "notLoaded", vec![])})).await;
            peer.notify("item/agentMessage/delta", of_turn(json!({"itemId": "answer-1", "delta": "is fine"}))).await;
            for (input, output) in [(100, 7), (130, 9)] {
                let usage = json!({"last": {"inputTokens": input, "outputTokens": output, "cachedInputTokens": 0, "reasoningOutputTokens": 0, "totalTokens": input + output}, "total": {"inputTokens": 999, "outputTokens": 99, "cachedInputTokens": 0, "reasoningOutputTokens": 0, "totalTokens": 1098}});
                peer.notify("thread/tokenUsage/updated", of_turn(json!({"tokenUsage": usage}))).await;
            }
            complete(&mut peer, "the code is fine").await;
            let _ = sent_tx.send((thread, start["params"].clone()));
            drain(&mut peer).await;
        });
        let (outcome, reported) = rig.run(Run::at(mode)).await;
        let (thread, turn) = sent_rx.await.unwrap();
        let row = format!("{mode:?}");
        assert!(matches!(&outcome, DriverOutcome::Answered { text, binding } if text == "the code is fine" && *binding == rig.binding(THREAD)), "{row}: {outcome:?}");
        assert_eq!(reported, ["accepted thread-1 as attempt-1", "draft the code ", "draft is fine", "usage 100/7", "usage 230/16"], "{row}");
        for key in ["approvalPolicy", "approvalsReviewer", "sandboxPolicy"] {
            assert_eq!(turn[key], policy[key], "{row}: {key}");
        }
        let sandbox = match policy["sandboxPolicy"]["type"].as_str() {
            Some("readOnly") => "read-only",
            Some("workspaceWrite") => "workspace-write",
            _ => "danger-full-access",
        };
        assert_eq!((&thread["approvalPolicy"], &thread["approvalsReviewer"], thread["sandbox"].as_str()), (&policy["approvalPolicy"], &policy["approvalsReviewer"], Some(sandbox)), "{row}");
        assert_eq!((thread["cwd"].as_str(), turn["cwd"].as_str()), (Some(workspace.as_str()), Some(workspace.as_str())), "{row}");
        assert_eq!(thread.get("config"), plan.then(mcp_off).as_ref(), "{row}");
        assert_eq!((turn["threadId"].as_str(), turn["clientUserMessageId"].as_str()), (Some(THREAD), Some(ATTEMPT)), "{row}");
        assert_eq!(turn["input"], json!([{"type": "text", "text": ASKED}]), "{row}");
    }
}

/// The version gate (design §6.1): a probe shakes hands with each Codex
/// executable once and keeps what its user agent showed, a version no older
/// than 0.179.0 or a refusal naming the one it found; a pre-release of
/// 0.179.0 is older. Rewriting the executable asks again. A Codex that
/// refuses a stable request as experimental is incompatible too: its
/// attempt does not start, and probes refuse it from then on without
/// starting it.
#[tokio::test]
async fn codex_is_gated_on_its_version() {
    let rig = Rig::new();
    let probe = || rig.probe(false, at(RuntimeMode::AutoAcceptEdits), None);
    for (version, refused) in [("0.178.0", true), ("0.179.0-alpha.2", true), ("0.179.0", false), ("0.180.1", false)] {
        std::fs::write(rig.codex.file(), version).unwrap();
        rig.codex.serve(move |mut peer| async move {
            let init = peer.expect("initialize").await;
            peer.reply(&init, json!({"userAgent": format!("miumiu/{version} (Mac OS 27.2.1; arm64) unknown (miumiu; 0)"), "codexHome": "/owner/.codex"})).await;
            drain(&mut peer).await;
        });
        let launches = rig.codex.launches();
        for _ in 0..2 {
            let probed = probe().await;
            match refused {
                true => assert_eq!((probed.available, probed.reason), (false, Some(format!("Codex 0.179.0 or later is required; this one reports `{version}`")))),
                false => assert_eq!((probed.available, probed.version, probed.profile_rev), (true, format!("codex-app-server/{version}"), rig.revision())),
            }
        }
        assert_eq!(rig.codex.launches(), launches + 1, "{version} is asked once");
    }

    std::fs::write(rig.codex.file(), "experimental").unwrap();
    rig.codex.serve(|mut peer| async move {
        peer.handshake("0.181.0").await;
        peer.read_config(&OWNER_SERVERS).await;
        let start = peer.expect("thread/start").await;
        peer.refuse(&start, "thread/start.environments requires experimentalApi capability").await;
        drain(&mut peer).await;
    });
    let (outcome, reported) = rig.run(Run::at(planned())).await;
    assert!(matches!(&outcome, DriverOutcome::NotStarted { reason } if reason.contains("as experimental")), "{outcome:?}");
    assert!(reported.is_empty(), "{reported:?}");
    let launches = rig.codex.launches();
    let refused = probe().await;
    assert!(!refused.available && refused.reason.as_deref().is_some_and(|r| r.contains("as experimental")), "{:?}", refused.reason);
    let (outcome, _) = rig.run(Run::at(planned())).await;
    assert!(matches!(&outcome, DriverOutcome::NotStarted { reason } if reason.contains("as experimental")), "{outcome:?}");
    assert_eq!(rig.codex.launches(), launches, "a Codex known incompatible is not started again");
}

/// Codex's approvals during a turn (design §6.4): a file change, judged by
/// the paths its item named, outside the workspace goes to the owner and is
/// accepted; one on a protected path is refused without asking; a command
/// goes to the owner and is declined. The same command again is about the
/// same thing, so a consent for the session covers it, while a later
/// approval of its item (a retry outside the sandbox) is about itself alone.
/// A host the call grants no web for is refused at once. Codex is only ever
/// told accept, decline or cancel.
#[tokio::test]
async fn approvals_go_to_the_owner_unless_the_mode_decides_them() {
    let rig = Rig::new();
    let (outside, secret) = (rig.workspace.parent().unwrap().join("outside.txt"), rig.secrets.join("key"));
    let (outside_text, secret_text, workspace) = (outside.display().to_string(), secret.display().to_string(), rig.workspace.display().to_string());
    let (answers_tx, answers_rx) = tokio::sync::oneshot::channel();
    let (secret_seen, workspace_seen) = (secret_text.clone(), workspace.clone());
    rig.codex.serve(move |mut peer| async move {
        let (secret_text, workspace) = (secret_seen, workspace_seen);
        peer.handshake("0.179.0").await;
        peer.start_thread(THREAD).await;
        peer.start_turn(TURN).await;
        let mut answers = Vec::new();
        for (item, path) in [("change-1", &outside_text), ("change-2", &secret_text)] {
            let change = json!({"type": "fileChange", "id": item, "changes": [{"path": path, "kind": {"type": "update", "move_path": null}, "diff": "@@"}], "status": "inProgress"});
            peer.notify("item/started", of_turn(json!({"item": change}))).await;
            answers.push(peer.ask("item/fileChange/requestApproval", of_turn(json!({"itemId": item, "reason": null, "grantRoot": null}))).await);
        }
        for (item, approval) in [("command-1", Value::Null), ("command-2", Value::Null), ("command-2", json!("retry-1"))] {
            let asked = of_turn(json!({"itemId": item, "approvalId": approval, "command": "npm test", "cwd": workspace, "reason": "run the tests"}));
            answers.push(peer.ask("item/commandExecution/requestApproval", asked).await);
        }
        let host = of_turn(json!({"itemId": "command-3", "networkApprovalContext": {"host": "example.com", "protocol": "https"}}));
        answers.push(peer.ask("item/commandExecution/requestApproval", host).await);
        complete(&mut peer, "done").await;
        let _ = answers_tx.send(answers);
        drain(&mut peer).await;
    });
    let reach = Reach { web: false, ..ALL };
    let verdicts = vec![Verdict::Allow, Verdict::Reject, Verdict::Allow, Verdict::Allow];
    let (outcome, reported) = rig.run(Run { reach, verdicts, ..Run::at(at(RuntimeMode::AutoAcceptEdits)) }).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "done"), "{outcome:?}");
    let answers: Vec<Value> = answers_rx.await.unwrap().into_iter().map(|line| line["result"]["decision"].clone()).collect();
    assert_eq!(answers, ["accept", "decline", "decline", "accept", "accept", "decline"]);
    let asked: Vec<&String> = reported.iter().filter(|line| line.starts_with("asked")).collect();
    assert_eq!(asked.len(), 4, "{reported:?}");
    assert!(asked[0].starts_with(&format!("asked FileChange change {} (update)", outside.display())), "{}", asked[0]);
    assert!(reported.iter().any(|line| line.starts_with("refused change-2: change") && line.contains(&secret_text)), "{reported:?}");
    assert!(asked[1].starts_with(&format!("asked Command run `npm test` in {workspace}: run the tests")), "{}", asked[1]);
    let subject = |line: &str| line.rsplit(" subject ").next().unwrap().to_owned();
    assert_eq!(subject(asked[1]), subject(asked[2]), "the same command is about the same thing");
    assert_ne!(subject(asked[3]), subject(asked[2]), "a retry of the item is about itself");
    assert!(subject(asked[1]).starts_with("codex:command:") && subject(asked[0]).starts_with("codex:file-change:"), "{asked:?}");
    assert!(reported.iter().any(|line| line.starts_with("refused command-3: reach example.com over https")), "{reported:?}");
}

/// The owner cancelling a request cancels the turn: Codex is told so, the
/// turn is interrupted, and the attempt ends cancelled once Codex ends the
/// turn interrupted. A request for permissions refused grants nothing.
#[tokio::test]
async fn a_cancelled_request_interrupts_the_turn() {
    let rig = Rig::new();
    let workspace = rig.workspace.display().to_string();
    let (answers_tx, answers_rx) = tokio::sync::oneshot::channel();
    rig.codex.serve(move |mut peer| async move {
        peer.handshake("0.179.0").await;
        peer.start_thread(THREAD).await;
        peer.start_turn(TURN).await;
        let network = json!({"enabled": true});
        let asked = of_turn(json!({"itemId": "permissions-1", "cwd": workspace, "permissions": {"network": network, "fileSystem": null}, "reason": null}));
        let permissions = peer.ask("item/permissions/requestApproval", asked).await;
        let command = peer.ask("item/commandExecution/requestApproval", of_turn(json!({"itemId": "command-1", "command": "make", "cwd": workspace}))).await;
        let interrupt = peer.expect("turn/interrupt").await;
        peer.reply(&interrupt, json!({})).await;
        peer.notify("turn/completed", json!({"threadId": THREAD, "turn": turn_of(TURN, "interrupted", "notLoaded", vec![])})).await;
        let _ = answers_tx.send((permissions["result"].clone(), command["result"].clone(), interrupt["params"].clone()));
        drain(&mut peer).await;
    });
    let (outcome, reported) = rig.run(Run { verdicts: vec![Verdict::Reject, Verdict::Cancel], ..Run::at(at(RuntimeMode::AutoAcceptEdits)) }).await;
    assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?} {reported:?}");
    let (permissions, command, interrupt) = answers_rx.await.unwrap();
    assert_eq!(permissions, json!({"permissions": {}, "scope": "turn"}));
    assert_eq!(command, json!({"decision": "cancel"}));
    assert_eq!(interrupt, json!({"threadId": THREAD, "turnId": TURN}));
}

/// What Codex asks that MiuMiu does not serve never stops the turn: an MCP
/// server's elicitation is declined and a tool's request for input left
/// unanswered, both typed and recorded; a dynamic tool call and an unknown
/// method get "method not found"; unknown notifications and fields are let
/// through.
#[tokio::test]
async fn requests_miumiu_does_not_serve_get_typed_refusals() {
    let rig = Rig::new();
    let (answers_tx, answers_rx) = tokio::sync::oneshot::channel();
    rig.codex.serve(move |mut peer| async move {
        peer.handshake("0.179.0").await;
        peer.start_thread(THREAD).await;
        peer.start_turn(TURN).await;
        peer.notify("thread/something/new", json!({"threadId": THREAD})).await;
        let elicitation = peer.ask("mcpServer/elicitation/request", json!({"threadId": THREAD, "turnId": TURN, "serverName": "calendar", "message": "Which calendar?", "mode": "form", "requestedSchema": {}})).await;
        let input = peer.ask("item/tool/requestUserInput", of_turn(json!({"itemId": "input-1", "questions": []}))).await;
        let tool = peer.ask("item/tool/call", of_turn(json!({"callId": "call-1", "tool": "lookup", "arguments": {}}))).await;
        let unknown = peer.ask("item/brand/newRequest", json!({})).await;
        peer.notify("item/completed", of_turn(json!({"item": answer_item("answer-1", "still answered"), "extra": {"novel": true}}))).await;
        peer.notify("turn/completed", json!({"threadId": THREAD, "turn": turn_of(TURN, "completed", "notLoaded", vec![]), "novel": 1})).await;
        let _ = answers_tx.send([elicitation["result"].clone(), input["result"].clone(), tool["error"]["code"].clone(), unknown["error"]["code"].clone()]);
        drain(&mut peer).await;
    });
    let (outcome, reported) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "still answered"), "{outcome:?}");
    assert_eq!(answers_rx.await.unwrap(), [json!({"action": "decline"}), json!({"answers": {}}), json!(-32601), json!(-32601)]);
    assert!(reported.contains(&"refused elicitation/calendar: the MCP server calendar asked for input: Which calendar?".to_owned()), "{reported:?}");
    assert!(reported.iter().any(|line| line.starts_with("refused input/input-1")), "{reported:?}");
}

/// The host's stop interrupts the turn, which Codex then has 10 s to end:
/// a plan attempt that Codex leaves running changed nothing and ends
/// cancelled; one that may have written awaits reconciliation.
#[tokio::test(start_paused = true)]
async fn an_interrupt_codex_ignores_is_cut_off() {
    for (mode, cancelled) in [(planned(), true), (at(RuntimeMode::AutoAcceptEdits), false)] {
        let rig = Rig::new();
        rig.codex.serve(move |mut peer| async move {
            peer.handshake("0.179.0").await;
            match cancelled {
                true => peer.start_plan_thread(THREAD).await,
                false => peer.start_thread(THREAD).await,
            };
            peer.start_turn(TURN).await;
            peer.expect("turn/interrupt").await;
            drain(&mut peer).await;
        });
        let started = tokio::time::Instant::now();
        let (outcome, _) = rig.run(Run { stopping: Stopping::OnceAccepted, ..Run::at(mode) }).await;
        assert!(started.elapsed() >= std::time::Duration::from_secs(10), "{:?}", started.elapsed());
        match cancelled {
            true => assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?}"),
            false => assert!(matches!(&outcome, DriverOutcome::NeedsReconciliation { .. }) && reason(&outcome).contains("within 10 s of the interrupt"), "{outcome:?}"),
        }
    }
}

/// An attempt continues its session's thread when the binding's revision is
/// this workspace's; a thread Codex no longer has gives way to a new one in
/// the same attempt. In plan both the resumed thread and the one that takes
/// its place have every MCP server off: Codex keeps no override of a thread,
/// so one opened with the owner's servers would have them again.
#[tokio::test]
async fn a_thread_codex_no_longer_has_gives_way_to_a_new_one() {
    let rig = Rig::new();
    let (resumed_tx, resumed_rx) = tokio::sync::oneshot::channel();
    rig.codex.serve(move |mut peer| async move {
        peer.handshake("0.179.0").await;
        peer.read_config(&OWNER_SERVERS).await;
        let resume = peer.expect("thread/resume").await;
        peer.refuse(&resume, "thread not found: thread-0").await;
        let start = peer.start_thread(THREAD).await;
        peer.list_servers(&OWNER_SERVERS.map(|name| (name, "disabled")), None).await;
        peer.start_turn(TURN).await;
        complete(&mut peer, "fresh").await;
        let _ = resumed_tx.send((resume["params"].clone(), start));
        drain(&mut peer).await;
    });
    let earlier = NativeBinding { native_thread_id: "thread-0".into(), turn_id: "attempt-0".into(), profile_rev: rig.revision(), storage_id: String::new() };
    let (outcome, _) = rig.run(Run { resume: Some(earlier), ..Run::at(planned()) }).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { binding, .. } if *binding == rig.binding(THREAD)), "{outcome:?}");
    let (resumed, started) = resumed_rx.await.unwrap();
    assert_eq!((resumed["threadId"].as_str(), &resumed["excludeTurns"]), (Some("thread-0"), &json!(true)));
    assert_eq!((&resumed["config"], &started["config"]), (&mcp_off(), &mcp_off()));
}

/// A plan thread has every MCP server off (design §6.10): the owner's,
/// named by Codex's own `config/read` for the workspace, and those plugins
/// and apps bring. The override is not taken on trust: once the thread is
/// open the driver lists its servers, page by page, and a server listed as
/// anything but `disabled` (one the override did not reach, or one Codex
/// has yet to start) stops the attempt before its turn, as does a server
/// switched off by name that no page lists (an empty or partial list shows
/// nothing of it) and Codex refusing to read its config or list the
/// servers. An owner with no MCP server configured gets an empty list and
/// the turn.
#[tokio::test]
async fn a_plan_thread_has_every_mcp_server_off() {
    let rig = Rig::new();
    let workspace = rig.workspace.display().to_string();
    let (read_tx, read_rx) = tokio::sync::oneshot::channel();
    rig.codex.serve(move |mut peer| async move {
        peer.handshake("0.179.0").await;
        let read = peer.read_config(&OWNER_SERVERS).await;
        peer.start_thread(THREAD).await;
        let first = peer.list_servers(&[("node_repl", "disabled")], Some("page-2")).await;
        let second = peer.list_servers(&[("pencil", "disabled")], None).await;
        peer.start_turn(TURN).await;
        complete(&mut peer, "read only").await;
        let _ = read_tx.send((read, first, second));
        drain(&mut peer).await;
    });
    let (outcome, _) = rig.run(Run::at(planned())).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "read only"), "{outcome:?}");
    let (read, first, second) = read_rx.await.unwrap();
    assert_eq!(read["cwd"].as_str(), Some(workspace.as_str()));
    assert_eq!((first["threadId"].as_str(), first.get("cursor"), second["cursor"].as_str()), (Some(THREAD), None, Some("page-2")));

    for (listed, left_on) in [
        (vec![("node_repl", "disabled"), ("cua_repl", "connected")], "Codex kept the MCP server `cua_repl` on (Connected) in a plan thread"),
        (vec![("pencil", "notStarted")], "Codex kept the MCP server `pencil` on (NotStarted) in a plan thread"),
        (vec![], "Codex did not list the MCP server `node_repl` as off in a plan thread"),
        (vec![("node_repl", "disabled")], "Codex did not list the MCP server `pencil` as off in a plan thread"),
    ] {
        rig.codex.serve(move |mut peer| async move {
            peer.handshake("0.179.0").await;
            peer.read_config(&OWNER_SERVERS).await;
            peer.start_thread(THREAD).await;
            peer.list_servers(&listed, None).await;
            assert!(drain(&mut peer).await.is_empty(), "no turn starts");
        });
        let (outcome, reported) = rig.run(Run::at(planned())).await;
        assert!(matches!(&outcome, DriverOutcome::NotStarted { reason } if reason == left_on), "{outcome:?}");
        assert!(reported.is_empty(), "{reported:?}");
    }

    rig.codex.serve(|mut peer| async move {
        peer.handshake("0.179.0").await;
        peer.read_config(&[]).await;
        peer.start_thread(THREAD).await;
        peer.list_servers(&[], None).await;
        peer.start_turn(TURN).await;
        complete(&mut peer, "no servers").await;
        drain(&mut peer).await;
    });
    let (outcome, _) = rig.run(Run::at(planned())).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "no servers"), "{outcome:?}");

    for refused in ["config/read", "mcpServerStatus/list"] {
        rig.codex.serve(move |mut peer| async move {
            peer.handshake("0.179.0").await;
            let read = peer.expect("config/read").await;
            if refused == "config/read" {
                peer.refuse(&read, "config unavailable").await;
            } else {
                peer.reply(&read, json!({"config": {}, "origins": {}})).await;
                let start = peer.start_thread(THREAD).await;
                assert_eq!(start["config"], json!({"mcp_servers": {}, "features": {"plugins": false, "apps": false}}));
                let list = peer.expect("mcpServerStatus/list").await;
                peer.refuse(&list, "no such thread").await;
            }
            assert!(drain(&mut peer).await.is_empty(), "no turn starts");
        });
        let (outcome, _) = rig.run(Run::at(planned())).await;
        assert!(matches!(&outcome, DriverOutcome::NotStarted { reason } if reason.starts_with(&format!("Codex refused {refused}"))), "{outcome:?}");
    }
}

/// An attempt that Codex's process left (or a restart cut off) before
/// `turn/start` was answered is bound all the same, to its thread and its
/// own id: after a restart `observe` finds the turn in the thread by the
/// message that opened it, newest first and page by page, reads a completed
/// turn's answer from its full items (the summary may lack it), fails a
/// failed one, leaves one cut short for reconciliation, and tells nothing
/// of a turn it cannot find.
#[tokio::test]
async fn a_turn_whose_receipt_was_lost_is_found_again_after_a_restart() {
    let rig = Rig::new();
    rig.codex.serve(|mut peer| async move {
        peer.handshake("0.179.0").await;
        peer.start_thread(THREAD).await;
        peer.expect("turn/start").await;
    });
    let (outcome, reported) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(matches!(outcome, DriverOutcome::NeedsReconciliation { .. }), "{outcome:?}");
    assert_eq!(reported, ["accepted thread-1 as attempt-1"]);

    let attempt = recorded(&rig, rig.binding(THREAD));
    let lists = |turn: Value| {
        move |mut peer: Peer| async move {
            peer.handshake("0.179.0").await;
            let first = peer.expect("thread/turns/list").await;
            assert_eq!((&first["params"]["limit"], first["params"].get("itemsView")), (&json!(8), None), "{first}");
            let newer = turn_of("turn-2", "completed", "summary", vec![opening("attempt-2")]);
            peer.reply(&first, json!({"data": [newer], "nextCursor": "page-2", "backwardsCursor": null})).await;
            let second = peer.expect("thread/turns/list").await;
            assert_eq!(second["params"]["cursor"], "page-2");
            let older = turn_of("turn-0", "completed", "summary", vec![opening("attempt-0")]);
            peer.reply(&second, json!({"data": [older, turn.clone()], "nextCursor": null})).await;
            if turn["status"] == "completed" && turn["items"][0]["clientId"] == ATTEMPT {
                let full = peer.expect("thread/turns/list").await;
                assert_eq!((&full["params"]["cursor"], &full["params"]["limit"], &full["params"]["itemsView"]), (&json!("page-2"), &json!(2), &json!("full")), "{full}");
                let items = vec![opening(ATTEMPT), json!({"type": "agentMessage", "id": "note", "text": "looking", "phase": "commentary"}), answer_item("answer", "recovered answer")];
                peer.reply(&full, json!({"data": [turn_of("turn-0", "completed", "full", vec![]), turn_of(TURN, "completed", "full", items)], "nextCursor": null})).await;
            }
            drain(&mut peer).await;
        }
    };
    rig.codex.serve(lists(turn_of(TURN, "completed", "summary", vec![opening(ATTEMPT), json!({"type": "agentMessage", "id": "note", "text": "looking", "phase": "commentary"})])));
    let observed = rig.driver.observe(&attempt).await;
    assert!(matches!(&observed, Some(DriverOutcome::Answered { text, binding }) if text == "recovered answer" && *binding == rig.binding(THREAD)), "{observed:?}");

    let mut failed = turn_of(TURN, "failed", "summary", vec![opening(ATTEMPT)]);
    failed["error"] = json!({"message": "usage limit reached"});
    rig.codex.serve(lists(failed));
    assert!(matches!(&rig.driver.observe(&attempt).await, Some(DriverOutcome::Failed { reason }) if reason == "usage limit reached"));
    rig.codex.serve(lists(turn_of(TURN, "inProgress", "summary", vec![opening(ATTEMPT)])));
    assert!(matches!(rig.driver.observe(&attempt).await, Some(DriverOutcome::NeedsReconciliation { .. })));
    rig.codex.serve(lists(turn_of("turn-9", "completed", "summary", vec![opening("attempt-9")])));
    assert!(rig.driver.observe(&attempt).await.is_none());
}

/// Codex runs its commands in its own sandbox, which cannot start inside
/// MiuMiu's `sandbox-exec` (O5, design §6.10): no process the driver starts,
/// for a probe, an attempt or a read after a restart, is under MiuMiu's
/// profile, and Codex runs where MiuMiu could confine no process at all.
#[tokio::test]
async fn codex_runs_in_its_own_sandbox_not_miumius() {
    let rig = Rig::with(ProcessPolicy::probe("/nonexistent/sandbox-exec".into(), Vec::new()).await);
    rig.codex.serve(|mut peer| async move {
        peer.handshake("0.179.0").await;
        drain(&mut peer).await;
    });
    let probed = rig.probe(false, at(RuntimeMode::AutoAcceptEdits), None).await;
    assert!(probed.available, "{:?}", probed.reason);

    rig.codex.serve(|mut peer| async move {
        peer.handshake("0.179.0").await;
        peer.start_thread(THREAD).await;
        peer.start_turn(TURN).await;
        complete(&mut peer, "edited").await;
        drain(&mut peer).await;
    });
    let (outcome, _) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "edited"), "{outcome:?}");

    rig.codex.serve(|mut peer| async move {
        peer.handshake("0.179.0").await;
        let list = peer.expect("thread/turns/list").await;
        peer.reply(&list, json!({"data": [turn_of(TURN, "failed", "summary", vec![opening(ATTEMPT)])], "nextCursor": null})).await;
        drain(&mut peer).await;
    });
    let observed = rig.driver.observe(&recorded(&rig, rig.binding(THREAD))).await;
    assert!(matches!(observed, Some(DriverOutcome::Failed { .. })), "{observed:?}");
    assert_eq!((rig.codex.launches(), rig.codex.profiled()), (3, 0));
}

/// The attempt a previous daemon dispatched to Codex in the rig's workspace
/// at auto-accept-edits and bound to `native`.
fn recorded(rig: &Rig, native: NativeBinding) -> AttemptRecord {
    let decision = RoutingDecision {
        policy_version: 1,
        host: "local".into(),
        advice: None,
        selected: Some("codex".into()),
        reason: "fixed".into(),
        candidates: vec![],
        workspace: Some(rig.workspace.clone()),
        profile_rev: Some(rig.revision()),
    };
    AttemptRecord {
        schema_version: 1,
        key: AttemptKey { run_id: "run".into(), attempt_id: ATTEMPT.into(), fence: 1 },
        session_id: "session".into(),
        previous: None,
        work: None,
        work_report_applicable: None,
        phase: AttemptPhase::NeedsReconciliation,
        decision,
        scope: AttemptScope { workspace: Some(rig.workspace.clone()), mode: at(RuntimeMode::AutoAcceptEdits), ..Default::default() },
        native: Some(native),
        acknowledged: true,
        control_revision: 1,
        created_at_ms: 0,
        updated_at_ms: 0,
        report: None,
        artifacts: vec![],
        pending_actions: vec![],
        completed_effects: 0,
        recent_effects: vec![],
        approvals: vec![],
        handoff: None,
        stop_requested: false,
        model_calls: 0,
        model_tokens: None,
        open_model_requests: 0,
        child_spend: crate::harness::ledger::Spend::zero(),
    }
}

/// A Work round runs on Codex only in plan, on the commit routing pinned;
/// Codex needs a workspace outside every protected directory.
#[tokio::test]
async fn codex_runs_a_work_round_only_in_plan_on_its_pinned_commit() {
    let rig = Rig::new();
    rig.codex.serve(|mut peer| async move {
        peer.handshake("0.179.0").await;
        drain(&mut peer).await;
    });
    let pinned = rig.probe(true, planned(), Some("abc123")).await;
    assert_eq!((pinned.available, pinned.checkout_rev.as_deref()), (true, Some("abc123")), "{:?}", pinned.reason);
    let unpinned = rig.probe(true, planned(), None).await;
    assert_eq!(unpinned.reason.as_deref(), Some("Codex runs a Work round only on a Git checkout the round names"));
    let writing = rig.probe(true, at(RuntimeMode::AutoAcceptEdits), Some("abc123")).await;
    assert_eq!(writing.reason.as_deref(), Some("Codex runs a Work round only in plan"));
    let secrets = rig.secrets.clone();
    let protected = rig.driver.probe(&ProbeTarget { profile: None, workspace: Some(&secrets), is_work: false, mode: planned(), pinned_checkout: None }).await;
    assert!(protected.reason.as_deref().is_some_and(|r| r.contains("is in a protected directory")), "{:?}", protected.reason);
    assert_eq!(rig.codex.launches(), 1, "only the first probe asked Codex its version");
}
