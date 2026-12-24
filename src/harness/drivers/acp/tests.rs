//! The ACP driver through its public entry, `HarnessDriver`, against a
//! scripted agent on an in-memory duplex.
use super::{
    peer::{Modes, Prompted, Script, ScriptedAgent},
    AcpDriver,
};
use crate::harness::{
    disclosure::Package,
    driver::{DriverEvent, DriverInput, DriverOutcome, DriverTurn, HarnessDriver, Probe, ProbeTarget},
    ledger::AttemptKey,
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

/// An entry mapping plan to the agent's `plan` mode.
fn entry(model: Option<&str>) -> AcpAgentConfig {
    AcpAgentConfig {
        command: "scripted".into(),
        args: Vec::new(),
        env: Vec::new(),
        model: model.map(str::to_owned),
        modes: AcpModes { plan: Some("plan".into()), approval_required: Some("default".into()), ..Default::default() },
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
        let mode = EffectiveMode { runtime: RuntimeMode::FullAccess, interaction: InteractionMode::Plan, requested: None, fallback: true };
        self.driver.probe(&ProbeTarget { profile: None, workspace: Some(workspace), is_work, mode, pinned_checkout: None }).await
    }

    async fn probe(&self) -> Probe {
        self.probe_in(&self.workspace(), false).await
    }

    /// The revision an attempt in the rig's workspace is bound to.
    async fn revision(&self) -> String {
        self.probe().await.profile_rev
    }

    /// Runs one attempt as routing would dispatch it, continuing `resume`;
    /// how it ended and what it reported, in order.
    async fn attempt(&self, resume: Option<NativeBinding>, stopping: Stopping) -> (DriverOutcome, Vec<String>) {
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
        let turn = DriverTurn { key: &key, decision: &decision, input: DriverInput::Disclosed { package: &package, resume }, stop: stop.clone(), events };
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
                    DriverEvent::Usage { .. } => "usage".into(),
                    DriverEvent::Evidence { .. } => "evidence".into(),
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

/// Whatever the agent asks permission for is rejected once, never as a
/// standing rule; with no option to reject once, the request is cancelled.
#[tokio::test]
async fn every_permission_an_agent_asks_for_is_rejected_once() {
    use v1::PermissionOptionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce};
    let rig = Rig::new(
        Script::answering([
            Prompted::AskPermission { options: vec![AllowAlways, AllowOnce, RejectOnce, RejectAlways] },
            Prompted::AskPermission { options: vec![AllowOnce, RejectAlways] },
        ]),
        entry(None),
    );
    for _ in 0..2 {
        let (outcome, _) = rig.attempt(None, Stopping::Never).await;
        assert!(matches!(&outcome, DriverOutcome::Answered { text, .. } if text == "asked"), "{outcome:?}");
    }
    let picked = rig.agent.seen.lock().unwrap().permissions.clone();
    let rejected_once = v1::RequestPermissionOutcome::Selected(v1::SelectedPermissionOutcome::new("option-2"));
    assert_eq!(picked, [rejected_once, v1::RequestPermissionOutcome::Cancelled]);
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

/// An agent that reports leaving plan during its turn, as a session mode or
/// through the mode option it was held to plan by, may have changed
/// something: its turn is cancelled and the attempt awaits reconciliation.
#[tokio::test]
async fn an_agent_that_leaves_plan_awaits_reconciliation() {
    let options = Modes::Options { mode: "default".into(), modes: vec!["default", "plan", "auto"], model: "slow".into(), models: vec!["slow"] };
    for modes in [Script::answering([]).modes, options] {
        let rig = Rig::new(Script { modes, ..Script::answering([Prompted::LeavePlan("auto")]) }, entry(None));
        let (outcome, _) = rig.attempt(None, Stopping::Never).await;
        assert!(matches!(outcome, DriverOutcome::NeedsReconciliation { .. }) && reason(&outcome).starts_with("the agent left plan for its mode `auto`"), "{outcome:?}");
        assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
    }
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
    assert_eq!((work.available, work.reason.as_deref()), (false, Some("an ACP agent does not run Work yet")));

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
