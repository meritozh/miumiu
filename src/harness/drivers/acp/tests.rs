//! The ACP driver through its public entry, `HarnessDriver`, against a
//! scripted agent on an in-memory duplex.
use super::{
    peer::{every_option, Asking, Modes, Prompted, Script, ScriptedAgent},
    AcpDriver,
};
use crate::harness::{
    disclosure::Package,
    driver::{DriverEvent, DriverInput, DriverModes, DriverOutcome, DriverTurn, HarnessDriver, Probe, ProbeTarget, Verdict},
    ledger::AttemptKey,
    permission::Reach,
    RoutingDecision,
};
use crate::tools::sandbox::{ProtectedPath, Protection, Sandbox};
use agent_client_protocol::v1::schema as v1;
use miumiu_contracts::{
    harness::NativeBinding,
    permission::{EffectiveMode, InteractionMode, RuntimeMode},
};
use plugin_config::{AcpAgentConfig, AcpModes};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const ASKED: &str = "{\"task\":\"review this change\"}";

/// An entry with agy's table (D1): plan to `plan`, approval-required and
/// auto-accept-edits to `default`, auto and full access to `auto`.
fn entry(model: Option<&str>) -> AcpAgentConfig {
    let mode = |id: &str| Some(id.to_owned());
    AcpAgentConfig {
        command: "scripted".into(),
        args: Vec::new(),
        env: Vec::new(),
        model: model.map(str::to_owned),
        modes: AcpModes { plan: mode("plan"), approval_required: mode("default"), auto_accept_edits: mode("default"), auto: mode("auto"), full_access: mode("auto") },
    }
}

/// The mode an attempt in plan runs at.
fn planned() -> EffectiveMode {
    EffectiveMode { runtime: RuntimeMode::FullAccess, interaction: InteractionMode::Plan, requested: None, fallback: true }
}

/// An attempt's mode at `runtime`, free to change things.
fn at(runtime: RuntimeMode) -> EffectiveMode {
    EffectiveMode { runtime, interaction: InteractionMode::Default, requested: Some(runtime), fallback: false }
}

/// Every capability a call may grant.
const ALL: Reach = Reach { write: true, shell: true, web: true };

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

    fn plan() -> Self {
        Self::at(planned())
    }
}

/// The driver of `scripted`, starting `agent` in a workspace of its own.
struct Rig {
    driver: AcpDriver,
    agent: ScriptedAgent,
    workspace: tempfile::TempDir,
}

/// When the test stops the attempt it runs.
#[derive(Clone, Copy, PartialEq)]
enum Stopping {
    Never,
    OnceAccepted,
    /// Once the first request reaches the owner, leaving it unanswered.
    OnceAsked,
}

impl Rig {
    fn new(script: Script, entry: AcpAgentConfig) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let agent = ScriptedAgent::new(script);
        let sandbox = Sandbox::new(workspace.path().to_owned(), Default::default()).unwrap();
        let driver = AcpDriver::new("scripted".into(), entry, Box::new(agent.clone()), sandbox);
        Self { driver, agent, workspace }
    }

    fn workspace(&self) -> PathBuf {
        self.workspace.path().canonicalize().unwrap()
    }

    async fn probe_in(&self, workspace: &Path, is_work: bool) -> Probe {
        self.driver.probe(&ProbeTarget { profile: None, workspace: Some(workspace), is_work, mode: planned(), pinned_checkout: None }).await
    }

    async fn probe(&self) -> Probe {
        self.probe_in(&self.workspace(), false).await
    }

    /// The revision an attempt in the rig's workspace is bound to.
    async fn revision(&self) -> String {
        self.probe().await.profile_rev
    }

    /// Runs one attempt in plan as routing would dispatch it, continuing
    /// `resume`; how it ended and what it reported, in order.
    async fn attempt(&self, resume: Option<NativeBinding>, stopping: Stopping) -> (DriverOutcome, Vec<String>) {
        self.run(Run { resume, stopping, ..Run::plan() }).await
    }

    /// Runs one attempt as `run` says; how it ended and what it reported, in
    /// order.
    async fn run(&self, run: Run) -> (DriverOutcome, Vec<String>) {
        let probe = self.probe().await;
        assert!(probe.available, "{:?}", probe.reason);
        let key = AttemptKey { run_id: "run".into(), attempt_id: "attempt-1".into(), fence: 1 };
        let decision = RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected: Some("scripted".into()),
            reason: "fixed".into(),
            candidates: Vec::new(),
            workspace: Some(self.workspace()),
            profile_rev: Some(probe.profile_rev),
        };
        let package = Package { prompt: ASKED.into(), sources: Vec::new(), epoch: 0 };
        let (events, mut reported) = mpsc::channel(64);
        let stop = CancellationToken::new();
        let input = DriverInput::Disclosed { package: &package, resume: run.resume, reach: run.reach };
        let turn = DriverTurn { key: &key, decision: &decision, input, stop: stop.clone(), events, mode: run.mode };
        let (stopping, mut verdicts) = (run.stopping, run.verdicts.into_iter());
        let watch = async {
            let (mut seen, mut unanswered) = (Vec::new(), Vec::new());
            while let Some(event) = reported.recv().await {
                seen.push(match event {
                    DriverEvent::Accepted { binding } => {
                        if stopping == Stopping::OnceAccepted {
                            stop.cancel();
                        }
                        format!("accepted {} as {}", binding.native_thread_id, binding.turn_id)
                    }
                    DriverEvent::Draft { text } => format!("draft {text}"),
                    DriverEvent::Usage { .. } => "usage".into(),
                    DriverEvent::Evidence { .. } => "evidence".into(),
                    DriverEvent::Activity { call } => format!("tool {} {} {}", call.id, call.kind, call.status),
                    DriverEvent::ContextUsage { used, size } => format!("context {used}/{size}"),
                    DriverEvent::Decided { id, allowed, .. } => format!("{} {id}", if allowed { "allowed" } else { "refused" }),
                    DriverEvent::Approval { request, answer } => {
                        let line = format!("asked {:?} {} subject {}", request.kind, request.description, request.subject);
                        match (stopping, verdicts.next()) {
                            (Stopping::OnceAsked, _) => {
                                stop.cancel();
                                unanswered.push(answer);
                            }
                            (_, Some(verdict)) => drop(answer.send(verdict)),
                            (_, None) => panic!("no verdict for {line}"),
                        }
                        line
                    }
                    DriverEvent::Widened { reason } => format!("widened: {reason}"),
                });
            }
            seen
        };
        let (outcome, seen) = tokio::time::timeout(std::time::Duration::from_secs(60), async { tokio::join!(self.driver.run(turn), watch) })
            .await
            .expect("the attempt ends");
        (outcome.unwrap(), seen)
    }

    /// What the agent got for each request, in order.
    fn answered(&self) -> Vec<v1::RequestPermissionOutcome> {
        self.agent.seen.lock().unwrap().permissions.clone()
    }
}

/// The agent's answer that picks its option number `at` (of
/// `every_option`: allow always, allow once, reject once, reject always).
fn picked(at: usize) -> v1::RequestPermissionOutcome {
    v1::RequestPermissionOutcome::Selected(v1::SelectedPermissionOutcome::new(format!("option-{at}")))
}

const ALLOWED_ONCE: usize = 1;
const REJECTED_ONCE: usize = 2;

fn answer(chunks: Vec<&'static str>) -> Prompted {
    Prompted::Answer { chunks, stop: v1::StopReason::EndTurn }
}

fn reason(outcome: &DriverOutcome) -> &str {
    match outcome {
        DriverOutcome::NotStarted { reason } | DriverOutcome::Failed { reason } | DriverOutcome::NeedsReconciliation { reason } => reason,
        other => panic!("no reason in {other:?}"),
    }
}

/// An attempt opens a session in its workspace, sets it to the agent's plan
/// mode, and sends the disclosed package as its prompt. Each chunk of the
/// agent's text reaches the turn's preview as it comes, after the attempt
/// was accepted as the agent's session; the whole text is the answer, bound
/// to that session and to the attempt. Once the attempt ends, its
/// connection is closed.
#[tokio::test]
async fn an_agent_answers_in_its_plan_mode_and_streams_its_draft() {
    let rig = Rig::new(Script::answering([answer(vec!["half ", "the answer"])]), entry(None));
    let revision = rig.revision().await;
    let (outcome, reported) = rig.attempt(None, Stopping::Never).await;

    let DriverOutcome::Answered { text, binding } = outcome else { panic!("{outcome:?}") };
    assert_eq!(text, "half the answer");
    assert_eq!((binding.native_thread_id.as_str(), binding.turn_id.as_str(), binding.profile_rev), ("session-1", "attempt-1", revision));
    assert_eq!(reported, ["accepted session-1 as attempt-1", "draft half ", "draft the answer"]);
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!((seen.new_sessions.as_slice(), seen.modes_set.as_slice()), ([rig.workspace()].as_slice(), ["plan".to_owned()].as_slice()));
    assert_eq!((seen.prompts.as_slice(), seen.closed), ([ASKED.to_owned()].as_slice(), 1));
}

/// A session the agent can load is loaded in place of a new one, and what
/// it replays of its history before answering stays out of the answer and
/// the preview (R21). A session bound under another revision, or an agent
/// that cannot load one, gets a new session.
#[tokio::test]
async fn a_loaded_session_leaves_its_replayed_history_out_of_the_answer() {
    let script = Script { replay: vec!["an old answer"], ..Script::answering([answer(vec!["the new answer"]), answer(vec!["fresh"])]) };
    let rig = Rig::new(script, entry(None));
    let earlier = |profile_rev: String| NativeBinding { native_thread_id: "earlier".into(), turn_id: "attempt-0".into(), profile_rev, storage_id: String::new() };
    let (outcome, reported) = rig.attempt(Some(earlier(rig.revision().await)), Stopping::Never).await;
    let DriverOutcome::Answered { text, binding } = outcome else { panic!("{outcome:?}") };
    assert_eq!((text.as_str(), binding.native_thread_id.as_str()), ("the new answer", "earlier"));
    assert_eq!(reported, ["accepted earlier as attempt-1", "draft the new answer"]);

    let (outcome, _) = rig.attempt(Some(earlier("another workspace".into())), Stopping::Never).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { binding, .. } if binding.native_thread_id == "session-1"), "{outcome:?}");
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!((seen.loaded.as_slice(), seen.new_sessions.len()), (["earlier".to_owned()].as_slice(), 1));
    drop(seen);

    let rig = Rig::new(Script { load_session: false, ..Script::answering([answer(vec!["fresh"])]) }, entry(None));
    let (outcome, _) = rig.attempt(Some(earlier(rig.revision().await)), Stopping::Never).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { binding, .. } if binding.native_thread_id == "session-1"), "{outcome:?}");
    assert!(rig.agent.seen.lock().unwrap().loaded.is_empty());
}

/// A session the agent refuses to load, one it no longer has, gives way to a
/// new session in the same attempt: the answer is bound to the new session,
/// which later turns continue, and the disclosed package carried the history.
#[tokio::test]
async fn a_session_the_agent_refuses_to_load_gives_way_to_a_new_one() {
    let rig = Rig::new(Script { refuses_load: true, ..Script::answering([answer(vec!["fresh"])]) }, entry(None));
    let earlier = NativeBinding { native_thread_id: "earlier".into(), turn_id: "attempt-0".into(), profile_rev: rig.revision().await, storage_id: String::new() };
    let (outcome, reported) = rig.attempt(Some(earlier), Stopping::Never).await;
    let DriverOutcome::Answered { text, binding } = outcome else { panic!("{outcome:?}") };
    assert_eq!((text.as_str(), binding.native_thread_id.as_str()), ("fresh", "session-1"));
    assert_eq!(reported, ["accepted session-1 as attempt-1", "draft fresh"]);
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!((seen.loaded.as_slice(), seen.new_sessions.as_slice()), (["earlier".to_owned()].as_slice(), [rig.workspace()].as_slice()));
}

/// An agent that offers its modes as a config option is held to plan
/// through it, and set to the entry's model through its model option. The
/// options it reports after each change, the mode still plan, do not count
/// as leaving plan.
#[tokio::test]
async fn an_agent_offering_its_modes_as_options_is_held_to_plan_and_given_its_model() {
    let modes = Modes::Options { mode: "default".into(), modes: vec!["default", "plan"], model: "slow".into(), models: vec!["slow", "fast"] };
    let rig = Rig::new(Script { modes, ..Script::answering([answer(vec!["planned"])]) }, entry(Some("fast")));
    let (outcome, _) = rig.attempt(None, Stopping::Never).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "planned"), "{outcome:?}");
    let set = rig.agent.seen.lock().unwrap().options_set.clone();
    assert_eq!(set, [("mode".to_owned(), "plan".to_owned()), ("model".to_owned(), "fast".to_owned())]);
}

/// An agent that cannot be held to plan, or given the entry's model, runs
/// nothing: the attempt never started, and the agent saw no prompt.
#[tokio::test]
async fn an_agent_that_cannot_be_held_to_plan_does_not_start() {
    let options = |models: Vec<&'static str>| Modes::Options { mode: "default".into(), modes: vec!["default", "plan"], model: "slow".into(), models };
    for (modes, model, expected) in [
        (Modes::Session { current: "default", offered: vec!["default", "auto"] }, None, "the agent offers no session mode `plan`"),
        (Modes::None, None, "the agent offers no session modes"),
        (options(vec!["slow"]), Some("fast"), "the agent's option `model` offers no value `fast`"),
    ] {
        let rig = Rig::new(Script { modes, ..Script::answering([answer(vec!["never"])]) }, entry(model));
        let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
        assert!(matches!(outcome, DriverOutcome::NotStarted { .. }) && reason(&outcome).starts_with(expected), "{outcome:?}");
        assert!(reported.is_empty() && rig.agent.seen.lock().unwrap().prompts.is_empty(), "{reported:?}");
    }
}

/// In plan, the agent may read, but whatever else it asks for is refused
/// once without asking the owner, never as a standing rule. With no option
/// to refuse once, the request is answered `Cancelled`, which in the
/// protocol means the turn was cancelled: the driver cancels the turn, and
/// the attempt ends as the agent ends it.
#[tokio::test]
async fn in_plan_an_agent_reads_and_is_refused_the_rest() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let workspace = rig.workspace();
    let file = workspace.join("notes.md");
    let mut no_reject = Asking::about("edit-2", v1::ToolKind::Edit, &[&file]);
    no_reject.options = vec![v1::PermissionOptionKind::AllowOnce, v1::PermissionOptionKind::RejectAlways];
    rig.agent.then(Prompted::Ask(vec![
        Asking::about("read-1", v1::ToolKind::Read, &[&file]),
        Asking::about("edit-1", v1::ToolKind::Edit, &[&file]),
        Asking::about("run-1", v1::ToolKind::Execute, &[]),
        no_reject,
    ]));
    let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
    assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?}");
    assert_eq!(rig.answered(), [picked(ALLOWED_ONCE), picked(REJECTED_ONCE), picked(REJECTED_ONCE), v1::RequestPermissionOutcome::Cancelled]);
    assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
    let decided: Vec<&String> = reported.iter().filter(|line| line.starts_with("allowed") || line.starts_with("refused")).collect();
    assert_eq!(decided, ["allowed read-1", "refused edit-1", "refused run-1", "refused edit-2"]);
}

/// What a request is about (the subject a session grant matches) stays the
/// same for the same request in the same workspace, and differs in another
/// workspace, so the owner's consent in one topic's workspace does not
/// cover the same command in another's (§3.3).
#[tokio::test]
async fn a_requests_subject_is_scoped_to_its_workspace() {
    async fn subject_in(rig: &Rig) -> String {
        let mut asking = Asking::about("run-1", v1::ToolKind::Execute, &[]);
        asking.request.fields.raw_input = Some(serde_json::json!({"command": "ls"}));
        rig.agent.then(Prompted::Ask(vec![asking]));
        let (_, reported) = rig.run(Run { verdicts: vec![Verdict::Allow], ..Run::at(at(RuntimeMode::AutoAcceptEdits)) }).await;
        reported.into_iter().find_map(|line| line.split_once(" subject ").map(|(_, subject)| subject.to_owned())).expect("the request went to the owner")
    }
    let (here, elsewhere) = (Rig::new(Script::answering([]), entry(None)), Rig::new(Script::answering([]), entry(None)));
    let first = subject_in(&here).await;
    assert_eq!(subject_in(&here).await, first, "the same request in the same workspace");
    assert_ne!(subject_in(&elsewhere).await, first, "the same request in another workspace");
    assert!(first.starts_with("scripted:execute:"), "{first}");
}

/// Each of MiuMiu's modes holds the session to the agent's mode its table
/// maps it to (D1): plan to `plan`, approval-required and auto-accept-edits
/// to `default` (the session's mode already), auto and full access to
/// `auto`. The driver runs the runtime modes the table maps.
#[tokio::test]
async fn each_mode_holds_the_session_to_the_agents_mode_its_table_maps() {
    use RuntimeMode::*;
    for (mode, set) in [(planned(), vec!["plan"]), (at(ApprovalRequired), vec![]), (at(AutoAcceptEdits), vec![]), (at(Auto), vec!["auto"]), (at(FullAccess), vec!["auto"])] {
        let rig = Rig::new(Script::answering([answer(vec!["held"])]), entry(None));
        assert_eq!(rig.driver.traits().modes, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&RuntimeMode::ALL)));
        let (outcome, _) = rig.run(Run::at(mode)).await;
        assert!(matches!(&outcome, DriverOutcome::Answered { .. }), "{outcome:?}");
        assert_eq!(rig.agent.seen.lock().unwrap().modes_set, set, "{mode:?}");
    }
    let plan_only = Rig::new(Script::answering([]), AcpAgentConfig { modes: AcpModes { plan: Some("plan".into()), ..Default::default() }, ..entry(None) });
    assert_eq!(plan_only.driver.traits().modes, DriverModes::PlanOnly);
}

/// At auto-accept-edits, an edit that names only paths inside the workspace
/// is allowed once without asking; one that reaches outside it, or names no
/// path, goes to the owner, whose verdicts answer it: allowed once (never
/// for good), refused once, or cancelled. A command asks too. A request
/// that names only its tool call is judged by what the agent reported of
/// that call before.
#[tokio::test]
async fn at_auto_accept_edits_edits_inside_the_workspace_run_and_the_rest_asks() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let workspace = rig.workspace();
    let (inside, outside) = (workspace.join("src/lib.rs"), std::env::temp_dir().canonicalize().unwrap().join("elsewhere.txt"));
    let announced = v1::ToolCall::new("edit-3", "edit announced").kind(v1::ToolKind::Edit).locations(vec![v1::ToolCallLocation::new(inside.clone())]);
    let bare = Asking { announce: Some(announced), request: v1::ToolCallUpdate::new("edit-3", v1::ToolCallUpdateFields::new()), options: every_option() };
    rig.agent.then(Prompted::Ask(vec![
        Asking::about("edit-1", v1::ToolKind::Edit, &[&inside]),
        Asking::about("edit-2", v1::ToolKind::Edit, &[&inside, &outside]),
        bare,
        Asking::about("edit-4", v1::ToolKind::Edit, &[]),
        Asking::about("run-1", v1::ToolKind::Execute, &[]),
        Asking::about("run-2", v1::ToolKind::Execute, &[]),
    ]));
    let run = Run { verdicts: vec![Verdict::Allow, Verdict::Reject, Verdict::Allow, Verdict::Cancel], ..Run::at(at(RuntimeMode::AutoAcceptEdits)) };
    let (outcome, reported) = rig.run(run).await;
    assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?}");
    assert_eq!(rig.answered(), [picked(ALLOWED_ONCE), picked(ALLOWED_ONCE), picked(ALLOWED_ONCE), picked(REJECTED_ONCE), picked(ALLOWED_ONCE), v1::RequestPermissionOutcome::Cancelled]);
    let asked: Vec<&String> = reported.iter().filter(|line| line.starts_with("asked")).collect();
    assert_eq!(asked.len(), 4, "{reported:?}");
    assert!(asked[0].starts_with("asked FileChange Edit edit-2 · edit · ") && asked[0].contains("elsewhere.txt"), "{}", asked[0]);
    assert!(asked[1].starts_with("asked FileChange Edit edit-4 · edit"), "{}", asked[1]);
    assert!(asked[2].starts_with("asked Command Execute run-1 · execute"), "{}", asked[2]);
    assert!(reported.contains(&"allowed edit-1".to_owned()) && reported.contains(&"allowed edit-3".to_owned()), "{reported:?}");
    assert!(reported.contains(&"tool edit-3 edit pending".to_owned()), "the announced call is recorded: {reported:?}");
}

/// At full access everything the call's features reach is allowed once
/// without asking; a command without the shell feature, or an edit without
/// workspace writes, is refused at any mode.
#[tokio::test]
async fn full_access_allows_what_the_features_reach() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let outside = std::env::temp_dir().canonicalize().unwrap().join("elsewhere.txt");
    let asks = || Prompted::Ask(vec![Asking::about("edit-1", v1::ToolKind::Edit, &[&outside]), Asking::about("run-1", v1::ToolKind::Execute, &[]), Asking::about("get-1", v1::ToolKind::Fetch, &[])]);
    rig.agent.then(asks());
    rig.agent.then(asks());
    let (outcome, reported) = rig.run(Run::at(at(RuntimeMode::FullAccess))).await;
    assert!(matches!(outcome, DriverOutcome::Answered { .. }), "{outcome:?}");
    assert!(!reported.iter().any(|line| line.starts_with("asked")), "{reported:?}");
    let reach = Reach { write: false, shell: false, web: true };
    rig.run(Run { reach, ..Run::at(at(RuntimeMode::FullAccess)) }).await;
    let allowed = picked(ALLOWED_ONCE);
    assert_eq!(rig.answered(), [allowed.clone(), allowed.clone(), allowed.clone(), picked(REJECTED_ONCE), picked(REJECTED_ONCE), allowed]);
}

/// A session whose agent does not offer the mode the attempt's mode maps to
/// falls back to the approval-required row, and its requests are judged at
/// approval-required: an edit inside the workspace asks. An agent offering
/// neither runs nothing.
#[tokio::test]
async fn a_session_without_its_mode_falls_back_to_approval_required() {
    let mut fallback = entry(None);
    fallback.modes.auto_accept_edits = Some("accept-edits".into());
    let rig = Rig::new(Script::answering([]), fallback);
    let inside = rig.workspace().join("lib.rs");
    rig.agent.then(Prompted::Ask(vec![Asking::about("edit-1", v1::ToolKind::Edit, &[&inside])]));
    let (outcome, reported) = rig.run(Run { verdicts: vec![Verdict::Allow], ..Run::at(at(RuntimeMode::AutoAcceptEdits)) }).await;
    assert!(matches!(outcome, DriverOutcome::Answered { .. }), "{outcome:?}");
    assert!(reported.iter().any(|line| line.starts_with("asked FileChange")), "{reported:?}");

    let mut neither = entry(None);
    (neither.modes.auto_accept_edits, neither.modes.approval_required) = (Some("accept-edits".into()), Some("careful".into()));
    let rig = Rig::new(Script::answering([answer(vec!["never"])]), neither);
    let (outcome, _) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(matches!(&outcome, DriverOutcome::NotStarted { reason } if reason.starts_with("the agent offers no session mode `accept-edits`")), "{outcome:?}");
}

/// Stopping an attempt while a request waits for the owner answers it
/// `Cancelled` before the turn is cancelled (the protocol's order), and the
/// attempt ends as the agent ends its turn: cancelled.
#[tokio::test]
async fn a_stopped_attempt_cancels_the_request_it_waits_on() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let outside = std::env::temp_dir().canonicalize().unwrap().join("elsewhere.txt");
    rig.agent.then(Prompted::Ask(vec![Asking::about("edit-1", v1::ToolKind::Edit, &[&outside])]));
    let (outcome, _) = rig.run(Run { stopping: Stopping::OnceAsked, ..Run::at(at(RuntimeMode::AutoAcceptEdits)) }).await;
    assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?}");
    assert_eq!(rig.answered(), [v1::RequestPermissionOutcome::Cancelled]);
    assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
}

/// What the agent reports of its tool calls is recorded as the calls change,
/// merged by id; its context size is reported as it changes, never as spend.
#[tokio::test]
async fn an_agents_tool_calls_and_context_size_are_reported_as_they_change() {
    let call = v1::ToolCall::new("read-1", "read the notes").kind(v1::ToolKind::Read);
    let done = v1::ToolCallUpdate::new("read-1", v1::ToolCallUpdateFields::new().status(v1::ToolCallStatus::Completed));
    let content = v1::ToolCallUpdate::new("read-1", v1::ToolCallUpdateFields::new().raw_output(serde_json::json!("contents")));
    let usage = || v1::SessionUpdate::UsageUpdate(v1::UsageUpdate::new(1200, 200_000));
    let updates = vec![v1::SessionUpdate::ToolCall(call), v1::SessionUpdate::ToolCallUpdate(done), v1::SessionUpdate::ToolCallUpdate(content), usage(), usage()];
    let rig = Rig::new(Script::answering([Prompted::Report(updates)]), entry(None));
    let (outcome, reported) = rig.run(Run::plan()).await;
    assert!(matches!(outcome, DriverOutcome::Answered { .. }), "{outcome:?}");
    assert_eq!(reported[1..4], ["tool read-1 read pending", "tool read-1 read completed", "context 1200/200000"]);
}

/// Stopping a running attempt cancels the agent's turn, and the attempt ends
/// as the agent ends it: cancelled.
#[tokio::test]
async fn a_stopped_attempt_cancels_the_agents_turn() {
    let rig = Rig::new(Script::answering([Prompted::UntilCancelled { chunk: "partial" }]), entry(None));
    let (outcome, reported) = rig.attempt(None, Stopping::OnceAccepted).await;
    assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?}");
    assert_eq!(reported[0], "accepted session-1 as attempt-1");
    assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
}

/// An agent that does not end its turn within 10 s of being cancelled is cut
/// off; a plan attempt changed nothing, so it ends cancelled.
#[tokio::test(start_paused = true)]
async fn an_agent_that_ignores_its_cancel_is_cut_off() {
    let rig = Rig::new(Script::answering([Prompted::Never]), entry(None));
    let started = tokio::time::Instant::now();
    let (outcome, _) = rig.attempt(None, Stopping::OnceAccepted).await;
    assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?}");
    assert!(started.elapsed() >= std::time::Duration::from_secs(10), "{:?}", started.elapsed());
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!((seen.cancels, seen.closed), (1, 1));
}

/// An agent that reports widening its mode during its turn, as a session
/// mode or through the mode option it was held by, may have changed what
/// the attempt's mode forbids (R24): the host is told at once, the turn is
/// cancelled, and the attempt awaits reconciliation. A mode no wider than
/// the attempt's (plan from auto-accept-edits) is no widening.
#[tokio::test]
async fn an_agent_that_widens_its_mode_awaits_reconciliation() {
    let options = Modes::Options { mode: "default".into(), modes: vec!["default", "plan", "auto"], model: "slow".into(), models: vec!["slow"] };
    for modes in [Script::answering([]).modes, options] {
        let rig = Rig::new(Script { modes, ..Script::answering([Prompted::Widen("auto")]) }, entry(None));
        let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
        const WIDENED: &str = "the agent left its mode `plan` for the wider mode `auto`";
        assert!(matches!(outcome, DriverOutcome::NeedsReconciliation { .. }) && reason(&outcome).starts_with(WIDENED), "{outcome:?}");
        assert!(reported.contains(&format!("widened: {WIDENED}")), "{reported:?}");
        assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
    }
    let narrower = v1::SessionUpdate::CurrentModeUpdate(v1::CurrentModeUpdate::new("plan"));
    let rig = Rig::new(Script::answering([Prompted::Report(vec![narrower])]), entry(None));
    let (outcome, _) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "reported"), "{outcome:?}");
}

/// An attempt that may change things and whose agent ignores its cancel
/// is cut off and left for reconciliation: what it changed is unknown.
#[tokio::test(start_paused = true)]
async fn an_attempt_that_may_write_and_ignores_its_cancel_awaits_reconciliation() {
    let rig = Rig::new(Script::answering([Prompted::Never]), entry(None));
    let (outcome, _) = rig.run(Run { stopping: Stopping::OnceAccepted, ..Run::at(at(RuntimeMode::AutoAcceptEdits)) }).await;
    assert!(matches!(outcome, DriverOutcome::NeedsReconciliation { .. }) && reason(&outcome).contains("within 10 s of being cancelled"), "{outcome:?}");
}

/// Each way the agent ends its turn ends the attempt: an empty answer,
/// running out of tokens or requests and refusing fail it; cancelling
/// cancels it.
#[tokio::test]
async fn each_way_an_agent_ends_its_turn_ends_the_attempt() {
    use v1::StopReason::{Cancelled, EndTurn, MaxTokens, MaxTurnRequests, Refusal};
    for (chunks, stop, expected) in [
        (vec![" "], EndTurn, Some("the agent ended its turn without an answer")),
        (vec!["cut"], MaxTokens, Some("the agent ran out of tokens")),
        (vec![], MaxTurnRequests, Some("the agent reached its limit of model requests")),
        (vec!["no"], Refusal, Some("the agent refused the request")),
        (vec!["half"], Cancelled, None),
    ] {
        let rig = Rig::new(Script::answering([Prompted::Answer { chunks, stop }]), entry(None));
        let (outcome, _) = rig.attempt(None, Stopping::Never).await;
        match expected {
            Some(expected) => assert!(matches!(outcome, DriverOutcome::Failed { .. }) && reason(&outcome) == expected, "{outcome:?}"),
            None => assert!(matches!(outcome, DriverOutcome::Cancelled), "{outcome:?}"),
        }
    }
}

/// A probe starts no agent: it reports the name and version the executable
/// gave at its last attempt, until the executable changes. It refuses a Work
/// round, a protected workspace and an entry that maps no mode to plan.
#[tokio::test]
async fn a_probe_starts_nothing_and_reports_the_version_last_given() {
    let rig = Rig::new(Script::answering([answer(vec!["done"])]), entry(None));
    let probe = rig.probe().await;
    assert!(probe.available && probe.checkout_rev.is_none(), "{:?}", probe.reason);
    assert_eq!(probe.version, "not started yet");
    assert!(rig.agent.seen.lock().unwrap().new_sessions.is_empty());
    rig.attempt(None, Stopping::Never).await;
    assert_eq!(rig.probe().await.version, "scripted-agent 1.0");
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(rig.agent.file(), "another agent").unwrap();
    assert_eq!(rig.probe().await.version, "not started yet");

    let work = rig.probe_in(&rig.workspace(), true).await;
    assert_eq!((work.available, work.reason.as_deref()), (false, Some("an ACP agent runs a Work round only on a Git checkout the round names")));
    let pinned = ProbeTarget { profile: None, workspace: Some(&rig.workspace()), is_work: true, mode: planned(), pinned_checkout: Some("abc123") };
    assert_eq!(rig.driver.probe(&pinned).await.checkout_rev.as_deref(), Some("abc123"));
    let free = ProbeTarget { mode: at(RuntimeMode::AutoAcceptEdits), ..pinned };
    assert_eq!(rig.driver.probe(&free).await.reason.as_deref(), Some("an ACP agent runs a Work round only in plan"));

    let data = rig.workspace().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let protected = Sandbox::protecting(rig.workspace(), Default::default(), &[ProtectedPath::new(&data, Protection::DaemonOwned)], &[], Default::default()).unwrap();
    let guarded = AcpDriver::new("scripted".into(), entry(None), Box::new(rig.agent.clone()), protected);
    let mode = EffectiveMode { runtime: RuntimeMode::FullAccess, interaction: InteractionMode::Plan, requested: None, fallback: true };
    let refused = guarded.probe(&ProbeTarget { profile: None, workspace: Some(&data), is_work: false, mode, pinned_checkout: None }).await;
    assert!(!refused.available && refused.reason.as_deref().unwrap().ends_with("is in a protected directory"), "{:?}", refused.reason);

    let unmapped = AcpAgentConfig { modes: AcpModes { auto: Some("auto".into()), ..Default::default() }, ..entry(None) };
    let rig = Rig::new(Script::answering([]), unmapped);
    assert_eq!(rig.probe().await.reason.as_deref(), Some("acpAgents.scripted maps no session mode to plan"));
}

/// A failure quotes the end of what the agent wrote to stderr.
#[tokio::test]
async fn a_failure_quotes_what_the_agent_wrote_to_stderr() {
    let rig = Rig::new(Script { modes: Modes::None, stderr: "not signed in", ..Script::answering([]) }, entry(None));
    let (outcome, _) = rig.attempt(None, Stopping::Never).await;
    assert!(reason(&outcome).ends_with("; the agent wrote: not signed in"), "{outcome:?}");
}
