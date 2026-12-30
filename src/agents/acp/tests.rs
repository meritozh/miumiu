//! The ACP driver through its public entry, `ExternalAgent`, against a
//! scripted agent on an in-memory duplex.
use super::{
    peer::{every_option, offering, Asking, Modes, Prompted, Script, ScriptedConnector},
    AcpDriver,
};
use crate::kernel::ports::{Observed, ExternalAgent, ExternalEnd, ExternalTarget, ExternalSpec, Probe, Verdict};
use crate::tools::sandbox::{ProtectedPath, Protection, Sandbox};
use acp_core::schema as v2;
use miumiu_core::{
    agents::NativeBinding,
    brief::Disclosure,
    permission::{DriverModes, EffectiveMode, InteractionMode, Reach, RuntimeMode},
    session::EffectKey,
    AgentOptionValue,
};
use plugin_config::{AcpModes, CustomAgent};
use std::{collections::BTreeMap, path::{Path, PathBuf}};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const ASKED: &str = "{\"task\":\"review this change\"}";

/// An entry with agy's table (D1): plan to `plan`, approval-required and
/// auto-accept-edits to `default`, auto and full access to `auto`.
fn entry(model: Option<&str>) -> CustomAgent {
    let mode = |id: &str| Some(id.to_owned());
    CustomAgent {
        command: "scripted".into(),
        args: Vec::new(),
        env: Vec::new(),
        model: model.map(str::to_owned),
        modes: AcpModes {
            plan: mode("plan"),
            approval_required: mode("default"),
            auto_accept_edits: mode("default"),
            auto: mode("auto"),
            full_access: mode("auto"),
        },
    }
}

/// The mode an attempt in plan runs at.
fn planned() -> EffectiveMode {
    EffectiveMode {
        runtime: RuntimeMode::FullAccess,
        interaction: InteractionMode::Plan,
        requested: None,
        fallback: true,
    }
}

/// An attempt's mode at `runtime`, free to change things.
fn at(runtime: RuntimeMode) -> EffectiveMode {
    EffectiveMode {
        runtime,
        interaction: InteractionMode::Default,
        requested: Some(runtime),
        fallback: false,
    }
}

/// Every capability a call may grant.
const ALL: Reach = Reach {
    write: true,
    shell: true,
    web: true,
};

/// How the test runs one attempt.
struct Run {
    mode: EffectiveMode,
    options: BTreeMap<String, AgentOptionValue>,
    reach: Reach,
    resume: Option<NativeBinding>,
    stopping: Stopping,
    /// What the host answers each request put to the owner, in order.
    verdicts: Vec<Verdict>,
}

impl Run {
    fn at(mode: EffectiveMode) -> Self {
        Self {
            mode,
            options: BTreeMap::new(),
            reach: ALL,
            resume: None,
            stopping: Stopping::Never,
            verdicts: Vec::new(),
        }
    }

    fn plan() -> Self {
        Self::at(planned())
    }
}

/// The driver of `scripted`, starting `agent` in a workspace of its own.
struct Rig {
    driver: AcpDriver,
    agent: ScriptedConnector,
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
    fn new(script: Script, entry: CustomAgent) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let agent = ScriptedConnector::new(script);
        let sandbox = Sandbox::new(workspace.path().to_owned(), Default::default()).unwrap();
        let driver = AcpDriver::new("scripted".into(), entry, Box::new(agent.clone()), sandbox);
        Self {
            driver,
            agent,
            workspace,
        }
    }

    fn workspace(&self) -> PathBuf {
        self.workspace.path().canonicalize().unwrap()
    }

    async fn probe_in(&self, workspace: &Path) -> anyhow::Result<Probe> {
        self.driver.probe(&ExternalTarget {
            profile: "scripted".into(), cwd: workspace.to_owned(), mode: planned()
        }).await
    }

    async fn probe(&self) -> Probe {
        self.probe_in(&self.workspace()).await.unwrap()
    }

    async fn revision(&self) -> String {
        self.probe().await.profile_rev
    }

    /// Runs one attempt in plan as routing would dispatch it, continuing
    /// `resume`; how it ended and what it reported, in order.
    async fn attempt(&self, resume: Option<NativeBinding>, stopping: Stopping) -> (ExternalEnd, Vec<String>) {
        self.run(Run {
            resume,
            stopping,
            ..Run::plan()
        })
        .await
    }

    /// Runs one attempt as `run` says; how it ended and what it reported, in
    /// order.
    async fn run(&self, run: Run) -> (ExternalEnd, Vec<String>) {
        let spec = ExternalSpec {
            target: ExternalTarget {profile: "scripted".into(), cwd: self.workspace(), mode: run.mode},
            options: run.options,
            probe: self.probe().await,
            key: EffectKey(uuid::Uuid::from_u128(1)),
            reach: run.reach,
        };
        let input = Disclosure {prompt: ASKED.into(), through: 1};
        let (events, mut reported) = mpsc::channel(64);
        let stop = CancellationToken::new();
        let turn = self.driver.prompt(&spec, run.resume.as_ref(), input, events, stop.clone());
        let (stopping, mut verdicts) = (run.stopping, run.verdicts.into_iter());
        let watch = async {
            let (mut seen, mut unanswered) = (Vec::new(), Vec::new());
            while let Some(event) = reported.recv().await {
                seen.push(match event {
                    Observed::Prepared { permit, .. } => {
                        permit.send(()).unwrap();
                        continue;
                    }
                    Observed::Accepted { binding, message_id } => {
                        assert!(!message_id.is_empty());
                        if stopping == Stopping::OnceAccepted {
                            stop.cancel();
                        }
                        format!("accepted {} as {}", binding.native_thread_id, binding.turn_id)
                    }
                    Observed::Options { options } => {
                        let pairs = options.into_iter().map(|option| {
                            let value = match option.value {
                                AgentOptionValue::Choice(value) => value,
                                AgentOptionValue::Toggle(value) => value.to_string(),
                            };
                            format!("{}={value}", option.id)
                        }).collect::<Vec<_>>();
                        format!("options {}", pairs.join(" "))
                    }
                    Observed::Draft { text } => format!("draft {text}"),
                    Observed::Usage { .. } => "usage".into(),
                    Observed::Activity { call } => format!("tool {} {} {}", call.id, call.kind, call.status),
                    Observed::ContextUsage { used, size } => format!("context {used}/{size}"),
                    Observed::Decided { id, allowed, .. } => format!("{} {id}", if allowed { "allowed" } else { "refused" }),
                    Observed::Permission { ask: request, answer } => {
                        let line = format!("asked {:?} {} subject {}", request.request.kind, request.description, request.subject.as_deref().unwrap_or("one-time"));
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
                    Observed::Widened { reason } => format!("widened: {reason}"),
                });
            }
            seen
        };
        let (outcome, seen) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(turn, watch)
        })
        .await
        .expect("the attempt ends");
        (outcome.unwrap(), seen)
    }

    /// What the agent got for each request, in order.
    fn answered(&self) -> Vec<v2::RequestPermissionOutcome> {
        self.agent.seen.lock().unwrap().permissions.clone()
    }
}

/// The agent's answer that picks its option number `at` (of
/// `every_option`: allow always, allow once, reject once, reject always).
fn picked(at: usize) -> v2::RequestPermissionOutcome {
    v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new(format!("option-{at}")))
}

const ALLOWED_ONCE: usize = 1;
const REJECTED_ONCE: usize = 2;

fn answer(chunks: Vec<&'static str>) -> Prompted {
    Prompted::Answer {
        chunks,
        stop: v2::StopReason::EndTurn,
    }
}

fn reason(outcome: &ExternalEnd) -> &str {
    match outcome {
        ExternalEnd::NotStarted { reason }
        | ExternalEnd::Failed { reason }
        | ExternalEnd::NeedsReconciliation { reason } => reason,
        other => panic!("no reason in {other:?}"),
    }
}

#[tokio::test]
async fn the_durable_permit_precedes_the_keyed_prompt_and_plan_has_no_mcp() {
    let rig = Rig::new(Script::answering([answer(vec!["only once"])]), entry(None));
    let spec = ExternalSpec {
        target: ExternalTarget {profile: "scripted".into(), cwd: rig.workspace(), mode: planned()},
        options: BTreeMap::new(),
        probe: rig.probe().await,
        key: EffectKey(uuid::Uuid::new_v4()),
        reach: ALL,
    };
    for allow in [false, true] {
        let (events, mut stream) = mpsc::channel(8);
        let input = Disclosure {prompt: ASKED.into(), through: 1};
        let attempt = rig.driver.prompt(&spec, None, input, events, CancellationToken::new());
        let respond = async {
            let Some(Observed::Prepared {binding, permit}) = stream.recv().await else {panic!()};
            assert!(rig.agent.seen.lock().unwrap().prompts.is_empty());
            assert_eq!(binding.turn_id, spec.key.0.to_string());
            if allow { permit.send(()).unwrap(); } else { drop(permit); }
            stream.recv().await
        };
        let (end, first) = tokio::join!(attempt, respond);
        if allow {
            assert!(matches!(end.unwrap(), ExternalEnd::Answered {..}));
            assert!(matches!(first, Some(Observed::Accepted {message_id, ..}) if !message_id.is_empty()));
        } else {
            assert!(matches!(end.unwrap(), ExternalEnd::NotStarted {..}));
            assert!(first.is_none());
        }
    }
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!(seen.keys, [Some(spec.key.0.to_string())]);
    assert_eq!(seen.mcp_counts, [0, 0]);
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

    let ExternalEnd::Answered { text, binding } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(text, "half the answer");
    assert_eq!(
        (
            binding.native_thread_id.as_str(),
            binding.turn_id.as_str(),
            binding.profile_rev
        ),
        ("session-1", "00000000-0000-0000-0000-000000000001", revision)
    );
    assert_eq!(
        reported,
        ["accepted session-1 as 00000000-0000-0000-0000-000000000001", "draft half ", "draft the answer"]
    );
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!(
        (seen.new_sessions.as_slice(), seen.modes_set.as_slice()),
        ([rig.workspace()].as_slice(), ["plan".to_owned()].as_slice())
    );
    assert_eq!((seen.prompts.as_slice(), seen.closed), ([ASKED.to_owned()].as_slice(), 1));
}

/// A session the agent can load is loaded in place of a new one, and what
/// it replays of its history before answering stays out of the answer and
/// the preview (R21). A delta bound to another revision cannot be sent.
#[tokio::test]
async fn a_loaded_session_leaves_its_replayed_history_out_of_the_answer() {
    let script = Script {
        replay: vec!["an old answer"],
        ..Script::answering([answer(vec!["the new answer"]), answer(vec!["fresh"])])
    };
    let rig = Rig::new(script, entry(None));
    let earlier = |profile_rev: String| NativeBinding {
        native_thread_id: "earlier".into(),
        turn_id: "attempt-0".into(),
        profile_rev,
        storage_id: String::new(),
    };
    let (outcome, reported) = rig.attempt(Some(earlier(rig.revision().await)), Stopping::Never).await;
    let ExternalEnd::Answered { text, binding } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        (text.as_str(), binding.native_thread_id.as_str()),
        ("the new answer", "earlier")
    );
    assert_eq!(reported, ["accepted earlier as 00000000-0000-0000-0000-000000000001", "draft the new answer"]);

    let (outcome, _) = rig.attempt(Some(earlier("another workspace".into())), Stopping::Never).await;
    assert!(matches!(outcome, ExternalEnd::NotStarted { .. }), "{outcome:?}");
    let (fresh, _) = rig.attempt(None, Stopping::Never).await;
    assert!(matches!(&fresh, ExternalEnd::Answered { binding, .. } if binding.native_thread_id == "session-1"));
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!(
        (seen.loaded.as_slice(), seen.new_sessions.len()),
        (["earlier".to_owned()].as_slice(), 1)
    );
    drop(seen);
}

/// A resume carries only a delta. Refusal sends no prompt, and a separate
/// self-contained request can still start a new session.
#[tokio::test]
async fn a_refused_resume_never_dispatches_the_delta_to_a_new_session() {
    let rig = Rig::new(
        Script {
            refuses_load: true,
            ..Script::answering([answer(vec!["fresh"])])
        },
        entry(None),
    );
    let earlier = NativeBinding {
        native_thread_id: "earlier".into(),
        turn_id: "attempt-0".into(),
        profile_rev: rig.revision().await,
        storage_id: String::new(),
    };
    let (outcome, reported) = rig.attempt(Some(earlier), Stopping::Never).await;
    assert!(matches!(outcome, ExternalEnd::ResumeRefused { .. }), "{outcome:?}");
    assert!(reported.is_empty());
    {
        let seen = rig.agent.seen.lock().unwrap();
        assert!(seen.prompts.is_empty() && seen.new_sessions.is_empty());
    }
    let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
    let ExternalEnd::Answered { text, binding } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!((text.as_str(), binding.native_thread_id.as_str()), ("fresh", "session-1"));
    assert_eq!(reported, ["accepted session-1 as 00000000-0000-0000-0000-000000000001", "draft fresh"]);
    let seen = rig.agent.seen.lock().unwrap();
    assert_eq!(
        (seen.loaded.as_slice(), seen.new_sessions.as_slice()),
        (["earlier".to_owned()].as_slice(), [rig.workspace()].as_slice())
    );
}

/// An agent that offers its modes as a config option is held to plan
/// through it, and set to the entry's model through its model option. The
/// options it reports after each change, the mode still plan, do not count
/// as leaving plan.
#[tokio::test]
async fn an_agent_offering_its_modes_as_options_is_held_to_plan_and_given_its_model() {
    let modes = Modes::Options {
        mode: "default".into(),
        modes: vec!["default", "plan"],
        model: "slow".into(),
        models: vec!["slow", "fast"],
    };
    let rig = Rig::new(
        Script {
            modes,
            ..Script::answering([answer(vec!["planned"])])
        },
        entry(Some("fast")),
    );
    let (outcome, _) = rig.attempt(None, Stopping::Never).await;
    assert!(
        matches!(&outcome, ExternalEnd::Answered { text, .. } if text == "planned"),
        "{outcome:?}"
    );
    let set = rig.agent.seen.lock().unwrap().options_set.clone();
    assert_eq!(
        set,
        [
            ("mode".to_owned(), "plan".to_owned()),
            ("model".to_owned(), "fast".to_owned())
        ]
    );
}

#[tokio::test]
async fn session_options_set_select_and_boolean_and_are_recorded_after_acceptance() {
    use AgentOptionValue::{Choice, Toggle};
    let group = |id: &'static str| {
        v2::SessionConfigSelectGroup::new(id, id, vec![v2::SessionConfigSelectOption::new(id, id)])
    };
    let script = Script {
        options: vec![
            v2::SessionConfigOption::select(
                "effort",
                "Effort",
                "low",
                vec![group("low"), group("high")],
            )
            .category(v2::SessionConfigOptionCategory::ThoughtLevel),
            v2::SessionConfigOption::boolean("ultracode", "Ultracode", false),
            v2::SessionConfigOption::boolean("fast", "Fast", false),
            v2::SessionConfigOption::select(
                "z-model",
                "Model",
                "small",
                vec![
                    v2::SessionConfigSelectOption::new("small", "Small"),
                    v2::SessionConfigSelectOption::new("large", "Large"),
                ],
            )
            .category(v2::SessionConfigOptionCategory::Model),
        ],
        ..Script::answering([answer(vec!["done"])])
    };
    let rig = Rig::new(script, entry(None));
    let (end, reported) = rig
        .run(Run {
            options: BTreeMap::from([
                ("ultracode".into(), Toggle(true)),
                ("fast".into(), Toggle(false)),
                ("effort".into(), Choice("high".into())),
                ("z-model".into(), Choice("large".into())),
            ]),
            ..Run::plan()
        })
        .await;
    assert!(matches!(end, ExternalEnd::Answered { .. }), "{end:?}");
    assert_eq!(
        rig.agent.seen.lock().unwrap().options_set,
        [
            ("mode".into(), "plan".into()),
            ("z-model".into(), "large".into()),
            ("effort".into(), "high".into()),
            ("ultracode".into(), "true".into()),
        ]
    );
    assert_eq!(
        reported,
        [
            "accepted session-1 as 00000000-0000-0000-0000-000000000001",
            "options effort=high ultracode=true fast=false z-model=large",
            "draft done",
        ]
    );
}

#[tokio::test]
async fn a_stale_or_mode_session_option_does_not_start() {
    use AgentOptionValue::{Choice, Toggle};
    let script = Script {
        modes: Modes::None,
        options: vec![
            v2::SessionConfigOption::select(
                "access",
                "Access",
                "plan",
                vec![
                    v2::SessionConfigSelectOption::new("plan", "Plan"),
                    v2::SessionConfigSelectOption::new("auto", "Auto"),
                ],
            )
            .category(v2::SessionConfigOptionCategory::Mode),
            v2::SessionConfigOption::boolean("mode", "Mode", false),
            v2::SessionConfigOption::boolean("flag", "Flag", false),
        ],
        ..Script::answering([])
    };
    let rig = Rig::new(script, entry(None));
    for (id, value, expected) in [
        (
            "gone",
            Toggle(true),
            "the agent no longer offers its option `gone`",
        ),
        (
            "access",
            Choice("auto".into()),
            "the agent's option `access` is its session mode, which MiuMiu's mode governs",
        ),
        (
            "mode",
            Toggle(true),
            "the agent's option `mode` is its session mode, which MiuMiu's mode governs",
        ),
        (
            "flag",
            Choice("true".into()),
            "the agent's option `flag` offers no values to choose from",
        ),
    ] {
        let (end, reported) = rig
            .run(Run {
                options: BTreeMap::from([(id.into(), value)]),
                ..Run::plan()
            })
            .await;
        assert!(matches!(end, ExternalEnd::NotStarted { .. }), "{end:?}");
        assert_eq!(reason(&end), expected);
        assert!(reported.is_empty());
    }
    let seen = rig.agent.seen.lock().unwrap();
    assert!(seen.options_set.is_empty() && seen.prompts.is_empty());
}

#[tokio::test]
async fn a_session_choice_overrides_the_entry_model() {
    let script = Script {
        modes: Modes::Options {
            mode: "plan".into(),
            modes: vec!["plan"],
            model: "base".into(),
            models: vec!["base", "slow", "fast"],
        },
        ..Script::answering([answer(vec!["done"])])
    };
    let rig = Rig::new(script, entry(Some("slow")));
    let (end, reported) = rig
        .run(Run {
            options: BTreeMap::from([("model".into(), AgentOptionValue::Choice("fast".into()))]),
            ..Run::plan()
        })
        .await;
    assert!(matches!(end, ExternalEnd::Answered { .. }), "{end:?}");
    assert_eq!(
        rig.agent.seen.lock().unwrap().options_set,
        [("model".into(), "fast".into())]
    );
    assert_eq!(reported[1], "options model=fast");
}

/// An agent that cannot be held to plan, or given the entry's model, runs
/// nothing: the attempt never started, and the agent saw no prompt.
#[tokio::test]
async fn an_agent_that_cannot_be_held_to_plan_does_not_start() {
    let options = |models: Vec<&'static str>| Modes::Options {
        mode: "default".into(),
        modes: vec!["default", "plan"],
        model: "slow".into(),
        models,
    };
    for (modes, model, expected) in [
        (
            Modes::Session {
                current: "default",
                offered: vec!["default", "auto"],
            },
            None,
            "the agent offers no session mode `plan`",
        ),
        (Modes::None, None, "the agent offers no session modes"),
        (
            options(vec!["slow"]),
            Some("fast"),
            "the agent's option `model` offers no value `fast`",
        ),
    ] {
        let rig = Rig::new(
            Script {
                modes,
                ..Script::answering([answer(vec!["never"])])
            },
            entry(model),
        );
        let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
        assert!(
            matches!(outcome, ExternalEnd::NotStarted { .. }) && reason(&outcome).starts_with(expected),
            "{outcome:?}"
        );
        assert!(
            reported.is_empty() && rig.agent.seen.lock().unwrap().prompts.is_empty(),
            "{reported:?}"
        );
    }
}

/// Why an attempt failed whose agent ended its turn with no answer after
/// one of its requests was refused.
const REFUSED_UNANSWERED: &str = "the agent ended its turn without an answer after one of its requests was refused";

/// An agent that ends its turn with no answer once the mode refuses one of
/// its requests fails the attempt, and the reason says a request was
/// refused (with nothing refused, an empty answer fails it plainly: see
/// `each_way_an_agent_ends_its_turn_ends_the_attempt`).
#[tokio::test]
async fn an_agent_that_quits_once_refused_fails_saying_so() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let file = rig.workspace().join("notes.md");
    rig.agent.then(Prompted::AskUntilRefused(vec![
        Asking::about("read-1", v2::ToolKind::Read, &[&file]),
        Asking::about("edit-1", v2::ToolKind::Edit, &[&file]),
    ]));
    let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
    assert!(
        matches!(outcome, ExternalEnd::Failed { .. }) && reason(&outcome) == REFUSED_UNANSWERED,
        "{outcome:?}"
    );
    assert!(
        reported.contains(&"allowed read-1".to_owned()) && reported.contains(&"refused edit-1".to_owned()),
        "{reported:?}"
    );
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
    let mut no_reject = Asking::about("edit-2", v2::ToolKind::Edit, &[&file]);
    no_reject.options = offering(&[v2::PermissionOptionKind::AllowOnce, v2::PermissionOptionKind::RejectAlways]);
    rig.agent.then(Prompted::Ask(vec![
        Asking::about("read-1", v2::ToolKind::Read, &[&file]),
        Asking::about("edit-1", v2::ToolKind::Edit, &[&file]),
        Asking::about("run-1", v2::ToolKind::Execute, &[]),
        no_reject,
    ]));
    let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
    assert!(matches!(outcome, ExternalEnd::Cancelled), "{outcome:?}");
    assert_eq!(
        rig.answered(),
        [
            picked(ALLOWED_ONCE),
            picked(REJECTED_ONCE),
            picked(REJECTED_ONCE),
            v2::RequestPermissionOutcome::Cancelled(v2::CancelledPermissionOutcome::new())
        ]
    );
    assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
    let decided: Vec<&String> = reported
        .iter()
        .filter(|line| line.starts_with("allowed") || line.starts_with("refused"))
        .collect();
    assert_eq!(
        decided,
        ["allowed read-1", "refused edit-1", "refused run-1", "refused edit-2"]
    );
}

/// What a request is about (the subject a session grant matches) stays the
/// same for the same request in the same workspace, and differs in another
/// workspace, so a change of workspace needs fresh consent (§3.3).
#[tokio::test]
async fn a_requests_subject_is_scoped_to_its_workspace() {
    async fn subject_in(rig: &Rig) -> String {
        let mut asking = Asking::about("run-1", v2::ToolKind::Execute, &[]);
        asking.request = v2::CommandPermissionSubject::new("ls", rig.workspace()).into();
        rig.agent.then(Prompted::Ask(vec![asking]));
        let (_, reported) = rig
            .run(Run {
                verdicts: vec![Verdict::Allow],
                ..Run::at(at(RuntimeMode::AutoAcceptEdits))
            })
            .await;
        reported
            .into_iter()
            .find_map(|line| line.split_once(" subject ").map(|(_, subject)| subject.to_owned()))
            .expect("the request went to the owner")
    }
    let (here, elsewhere) = (
        Rig::new(Script::answering([]), entry(None)),
        Rig::new(Script::answering([]), entry(None)),
    );
    let first = subject_in(&here).await;
    assert_eq!(subject_in(&here).await, first, "the same request in the same workspace");
    assert_ne!(subject_in(&elsewhere).await, first, "the same request in another workspace");
    assert!(first.starts_with("scripted:execute:"), "{first}");
}

/// Even full access asks about a dangling link. Approval follows resolved
/// aliases, and keeps the exact names of targets that could not be resolved.
#[tokio::test]
async fn approval_keeps_unresolved_locations_alongside_canonical_ones() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let workspace = rig.workspace();
    let directory = workspace.join("src");
    let alias = workspace.join("alias");
    let broken = workspace.join("broken");
    std::fs::create_dir(&directory).unwrap();
    std::os::unix::fs::symlink(&directory, &alias).unwrap();
    std::os::unix::fs::symlink(workspace.join("missing"), &broken).unwrap();
    let edit = |paths: &[&Path]| Asking::about("edit", v2::ToolKind::Edit, paths);
    rig.agent.then(Prompted::Ask(vec![
        edit(&[&alias.join("file"), &broken.join("a")]),
        edit(&[&broken.join("a"), &directory.join("file")]),
        edit(&[&broken.join("b"), &directory.join("file")]),
    ]));
    let (outcome, reported) = rig
        .run(Run {
            verdicts: vec![Verdict::Allow, Verdict::Allow, Verdict::Reject],
            ..Run::at(at(RuntimeMode::FullAccess))
        })
        .await;
    assert!(matches!(outcome, ExternalEnd::Answered { .. }), "{outcome:?}");
    let subjects: Vec<_> = reported
        .iter()
        .filter_map(|line| line.split_once(" subject ").map(|(_, subject)| subject))
        .collect();
    assert_eq!(subjects.len(), 3, "{reported:?}");
    assert_eq!(subjects[0], subjects[1]);
    assert_ne!(subjects[1], subjects[2]);
    assert_eq!(rig.answered(), [picked(ALLOWED_ONCE), picked(ALLOWED_ONCE), picked(REJECTED_ONCE)]);
}

/// Each of MiuMiu's modes holds the session to the agent's mode its table
/// maps it to (D1): plan to `plan`, approval-required and auto-accept-edits
/// to `default` (the session's mode already), auto and full access to
/// `auto`. The driver runs the runtime modes the table maps.
#[tokio::test]
async fn each_mode_holds_the_session_to_the_agents_mode_its_table_maps() {
    use RuntimeMode::*;
    for (mode, set) in [
        (planned(), vec!["plan"]),
        (at(ApprovalRequired), vec![]),
        (at(AutoAcceptEdits), vec![]),
        (at(Auto), vec!["auto"]),
        (at(FullAccess), vec!["auto"]),
    ] {
        let rig = Rig::new(Script::answering([answer(vec!["held"])]), entry(None));
        assert_eq!(
            rig.driver.traits().modes,
            DriverModes::Runtime(miumiu_core::permission::RuntimeModes::of(&RuntimeMode::ALL))
        );
        let (outcome, _) = rig.run(Run::at(mode)).await;
        assert!(matches!(&outcome, ExternalEnd::Answered { .. }), "{outcome:?}");
        assert_eq!(rig.agent.seen.lock().unwrap().modes_set, set, "{mode:?}");
    }
    let plan_only = Rig::new(
        Script::answering([]),
        CustomAgent {
            modes: AcpModes {
                plan: Some("plan".into()),
                ..Default::default()
            },
            ..entry(None)
        },
    );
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
    let (inside, outside) = (
        workspace.join("src/lib.rs"),
        std::env::temp_dir().canonicalize().unwrap().join("elsewhere.txt"),
    );
    let announced = v2::ToolCallUpdate::new("edit-3")
        .title("edit announced".to_owned())
        .kind(v2::ToolKind::Edit)
        .locations(vec![v2::ToolCallLocation::new(inside.clone())]);
    let bare = Asking {
        before: vec![v2::SessionUpdate::ToolCallUpdate(announced)],
        request: v2::ToolCallUpdate::new("edit-3").into(),
        options: every_option(),
        after: Vec::new(),
    };
    rig.agent.then(Prompted::Ask(vec![
        Asking::about("edit-1", v2::ToolKind::Edit, &[&inside]),
        Asking::about("edit-2", v2::ToolKind::Edit, &[&inside, &outside]),
        bare,
        Asking::about("edit-4", v2::ToolKind::Edit, &[]),
        Asking::about("run-1", v2::ToolKind::Execute, &[]),
        Asking::about("run-2", v2::ToolKind::Execute, &[]),
    ]));
    let run = Run {
        verdicts: vec![Verdict::Allow, Verdict::Reject, Verdict::Allow, Verdict::Cancel],
        ..Run::at(at(RuntimeMode::AutoAcceptEdits))
    };
    let (outcome, reported) = rig.run(run).await;
    assert!(matches!(outcome, ExternalEnd::Cancelled), "{outcome:?}");
    assert_eq!(
        rig.answered(),
        [
            picked(ALLOWED_ONCE),
            picked(ALLOWED_ONCE),
            picked(ALLOWED_ONCE),
            picked(REJECTED_ONCE),
            picked(ALLOWED_ONCE),
            v2::RequestPermissionOutcome::Cancelled(v2::CancelledPermissionOutcome::new())
        ]
    );
    let asked: Vec<&String> = reported.iter().filter(|line| line.starts_with("asked")).collect();
    assert_eq!(asked.len(), 4, "{reported:?}");
    assert!(
        asked[0].starts_with("asked FileChange Edit edit-2 · edit · ") && asked[0].contains("elsewhere.txt"),
        "{}",
        asked[0]
    );
    assert!(asked[1].starts_with("asked FileChange Edit edit-4 · edit"), "{}", asked[1]);
    assert!(asked[2].starts_with("asked Command Execute run-1 · execute"), "{}", asked[2]);
    assert!(
        reported.contains(&"allowed edit-1".to_owned()) && reported.contains(&"allowed edit-3".to_owned()),
        "{reported:?}"
    );
    assert!(
        reported.contains(&"tool edit-3 edit pending".to_owned()),
        "the announced call is recorded: {reported:?}"
    );
}

/// A command's working directory and its previously announced targets
/// both count, even at full access.
#[tokio::test]
async fn a_command_cannot_replace_a_protected_target_with_its_cwd() {
    let mut rig = Rig::new(Script::answering([]), entry(None));
    let data = rig.workspace().join("data");
    std::fs::create_dir(&data).unwrap();
    rig.driver.sandbox = Sandbox::protecting(
        rig.workspace(), Default::default(), &[ProtectedPath::new(&data, Protection::DaemonOwned)], &[], Default::default(),
    ).unwrap();
    let ask = |id: &'static str, cwd: PathBuf, target: PathBuf| Asking {
        before: vec![v2::SessionUpdate::ToolCallUpdate(
            v2::ToolCallUpdate::new(id).locations(vec![v2::ToolCallLocation::new(target)]),
        )],
        request: v2::CommandPermissionSubject::new("ls", cwd).tool_call_id(v2::ToolCallId::new(id)).into(),
        options: every_option(),
        after: vec![],
    };
    rig.agent.then(Prompted::Ask(vec![
        ask("target", rig.workspace(), data.clone()),
        ask("cwd", data, rig.workspace()),
        ask("safe", rig.workspace(), rig.workspace()),
    ]));
    let (outcome, reported) = rig.run(Run::at(at(RuntimeMode::FullAccess))).await;
    assert!(matches!(outcome, ExternalEnd::Answered { .. }), "{outcome:?}");
    assert_eq!(rig.answered(), [picked(REJECTED_ONCE), picked(REJECTED_ONCE), picked(ALLOWED_ONCE)]);
    assert!(reported.iter().any(|line| line == "tool safe execute pending"));
}

/// At full access everything the call's features reach is allowed once
/// without asking; a command without the shell feature, or an edit without
/// workspace writes, is refused at any mode.
#[tokio::test]
async fn full_access_allows_what_the_features_reach() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let outside = std::env::temp_dir().canonicalize().unwrap().join("elsewhere.txt");
    let asks = || {
        Prompted::Ask(vec![
            Asking::about("edit-1", v2::ToolKind::Edit, &[&outside]),
            Asking::about("run-1", v2::ToolKind::Execute, &[]),
            Asking::about("get-1", v2::ToolKind::Fetch, &[]),
        ])
    };
    rig.agent.then(asks());
    rig.agent.then(asks());
    let (outcome, reported) = rig.run(Run::at(at(RuntimeMode::FullAccess))).await;
    assert!(matches!(outcome, ExternalEnd::Answered { .. }), "{outcome:?}");
    assert!(!reported.iter().any(|line| line.starts_with("asked")), "{reported:?}");
    let reach = Reach {
        write: false,
        shell: false,
        web: true,
    };
    rig.run(Run {
        reach,
        ..Run::at(at(RuntimeMode::FullAccess))
    })
    .await;
    let allowed = picked(ALLOWED_ONCE);
    assert_eq!(
        rig.answered(),
        [
            allowed.clone(),
            allowed.clone(),
            allowed.clone(),
            picked(REJECTED_ONCE),
            picked(REJECTED_ONCE),
            allowed
        ]
    );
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
    rig.agent
        .then(Prompted::Ask(vec![Asking::about("edit-1", v2::ToolKind::Edit, &[&inside])]));
    let (outcome, reported) = rig
        .run(Run {
            verdicts: vec![Verdict::Allow],
            ..Run::at(at(RuntimeMode::AutoAcceptEdits))
        })
        .await;
    assert!(matches!(outcome, ExternalEnd::Answered { .. }), "{outcome:?}");
    assert!(
        reported.iter().any(|line| line.starts_with("asked FileChange")),
        "{reported:?}"
    );

    let mut neither = entry(None);
    (neither.modes.auto_accept_edits, neither.modes.approval_required) = (Some("accept-edits".into()), Some("careful".into()));
    let rig = Rig::new(Script::answering([answer(vec!["never"])]), neither);
    let (outcome, _) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(
        matches!(&outcome, ExternalEnd::NotStarted { reason } if reason.starts_with("the agent offers no session mode `accept-edits`")),
        "{outcome:?}"
    );
}

/// Stopping an attempt while a request waits for the owner answers it
/// `Cancelled` before the turn is cancelled (the protocol's order), and the
/// attempt ends as the agent ends its turn: cancelled.
#[tokio::test]
async fn a_stopped_attempt_cancels_the_request_it_waits_on() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let outside = std::env::temp_dir().canonicalize().unwrap().join("elsewhere.txt");
    rig.agent
        .then(Prompted::Ask(vec![Asking::about("edit-1", v2::ToolKind::Edit, &[&outside])]));
    let (outcome, _) = rig
        .run(Run {
            stopping: Stopping::OnceAsked,
            ..Run::at(at(RuntimeMode::AutoAcceptEdits))
        })
        .await;
    assert!(matches!(outcome, ExternalEnd::Cancelled), "{outcome:?}");
    assert_eq!(
        rig.answered(),
        [v2::RequestPermissionOutcome::Cancelled(v2::CancelledPermissionOutcome::new())]
    );
    assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
}

/// What the agent reports of its tool calls is recorded as the calls change,
/// merged by id; its context size is reported as it changes, never as spend.
#[tokio::test]
async fn an_agents_tool_calls_and_context_size_are_reported_as_they_change() {
    let call = v2::ToolCallUpdate::new("read-1")
        .title("read the notes".to_owned())
        .kind(v2::ToolKind::Read);
    let done = v2::ToolCallUpdate::new("read-1").status(v2::ToolCallStatus::Completed);
    let content = v2::ToolCallUpdate::new("read-1").raw_output(serde_json::json!("contents"));
    let usage = || v2::SessionUpdate::UsageUpdate(v2::UsageUpdate::new().used(1200).size(200_000));
    let updates = vec![
        v2::SessionUpdate::ToolCallUpdate(call),
        v2::SessionUpdate::ToolCallUpdate(done),
        v2::SessionUpdate::ToolCallUpdate(content),
        usage(),
        usage(),
    ];
    let rig = Rig::new(Script::answering([Prompted::Report(updates)]), entry(None));
    let (outcome, reported) = rig.run(Run::plan()).await;
    assert!(matches!(outcome, ExternalEnd::Answered { .. }), "{outcome:?}");
    assert_eq!(
        reported[1..4],
        [
            "tool read-1 read pending",
            "tool read-1 read completed",
            "context 1200/200000"
        ]
    );
}

/// Stopping a running attempt cancels the agent's turn, and the attempt ends
/// as the agent ends it: cancelled.
#[tokio::test]
async fn a_stopped_attempt_cancels_the_agents_turn() {
    let rig = Rig::new(
        Script::answering([Prompted::UntilCancelled { chunk: "partial" }]),
        entry(None),
    );
    let (outcome, reported) = rig.attempt(None, Stopping::OnceAccepted).await;
    assert!(matches!(outcome, ExternalEnd::Cancelled), "{outcome:?}");
    assert_eq!(reported[0], "accepted session-1 as 00000000-0000-0000-0000-000000000001");
    assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
}

/// An agent that does not end its turn within 10 s of being cancelled is cut
/// off; a plan attempt changed nothing, so it ends cancelled.
#[tokio::test(start_paused = true)]
async fn an_agent_that_ignores_its_cancel_is_cut_off() {
    let rig = Rig::new(Script::answering([Prompted::Never]), entry(None));
    let started = tokio::time::Instant::now();
    let (outcome, _) = rig.attempt(None, Stopping::OnceAccepted).await;
    assert!(matches!(outcome, ExternalEnd::Cancelled), "{outcome:?}");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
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
    let options = Modes::Options {
        mode: "default".into(),
        modes: vec!["default", "plan", "auto"],
        model: "slow".into(),
        models: vec!["slow"],
    };
    for modes in [Script::answering([]).modes, options] {
        let rig = Rig::new(
            Script {
                modes,
                ..Script::answering([Prompted::Widen("auto")])
            },
            entry(None),
        );
        let (outcome, reported) = rig.attempt(None, Stopping::Never).await;
        const WIDENED: &str = "the agent left its mode `plan` for the wider mode `auto`";
        assert!(
            matches!(outcome, ExternalEnd::NeedsReconciliation { .. }) && reason(&outcome).starts_with(WIDENED),
            "{outcome:?}"
        );
        assert!(reported.contains(&format!("widened: {WIDENED}")), "{reported:?}");
        assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
    }
    let narrower = v2::SessionUpdate::ConfigOptionUpdate(v2::ConfigOptionUpdate::new(super::peer::offered(&Modes::Session {
        current: "plan",
        offered: vec!["plan"],
    })));
    let rig = Rig::new(Script::answering([Prompted::Report(vec![narrower])]), entry(None));
    let (outcome, _) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(
        matches!(&outcome, ExternalEnd::Answered { text, .. } if text == "reported"),
        "{outcome:?}"
    );
}

/// An attempt that may change things and whose agent ignores its cancel
/// is cut off and left for reconciliation: what it changed is unknown.
#[tokio::test(start_paused = true)]
async fn an_attempt_that_may_write_and_ignores_its_cancel_awaits_reconciliation() {
    let rig = Rig::new(Script::answering([Prompted::Never]), entry(None));
    let (outcome, _) = rig
        .run(Run {
            stopping: Stopping::OnceAccepted,
            ..Run::at(at(RuntimeMode::AutoAcceptEdits))
        })
        .await;
    assert!(
        matches!(outcome, ExternalEnd::NeedsReconciliation { .. })
            && reason(&outcome).contains("within 10 s of being cancelled"),
        "{outcome:?}"
    );
}

/// Each way the agent ends its turn ends the attempt: an empty answer,
/// running out of tokens or requests and refusing fail it; cancelling
/// cancels it.
#[tokio::test]
async fn each_way_an_agent_ends_its_turn_ends_the_attempt() {
    use v2::StopReason::{Cancelled, EndTurn, MaxTokens, MaxTurnRequests, Refusal};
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
            Some(expected) => assert!(
                matches!(outcome, ExternalEnd::Failed { .. }) && reason(&outcome) == expected,
                "{outcome:?}"
            ),
            None => assert!(matches!(outcome, ExternalEnd::Cancelled), "{outcome:?}"),
        }
    }
}

#[tokio::test]
async fn replacing_the_workspace_invalidates_its_native_session() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let dir = rig.workspace().join("project");
    std::fs::create_dir(&dir).unwrap();
    let first = rig.probe_in(&dir).await.unwrap();
    std::fs::write(dir.join("note"), "edit").unwrap();
    assert_eq!(rig.probe_in(&dir).await.unwrap().profile_rev, first.profile_rev);
    std::fs::rename(&dir, rig.workspace().join("old")).unwrap();
    std::fs::create_dir(&dir).unwrap();
    let replacement = rig.probe_in(&dir).await.unwrap();
    assert_ne!(replacement.profile_rev, first.profile_rev);
}

/// A probe starts no agent: it reports the name and version the executable
/// gave at its last attempt, until the executable changes. It refuses a
/// protected workspace and an entry that maps no mode to plan.
#[tokio::test]
async fn a_probe_starts_nothing_and_reports_the_version_last_given() {
    let rig = Rig::new(Script::answering([answer(vec!["done"])]), entry(None));
    let probe = rig.probe().await;
    assert!(probe.checkout_rev.is_none());
    assert_eq!(probe.version, "not started yet");
    assert!(rig.agent.seen.lock().unwrap().new_sessions.is_empty());
    rig.attempt(None, Stopping::Never).await;
    let known = rig.probe().await;
    assert_eq!(known.version, "scripted-agent 1.0");
    assert_eq!(known.profile_rev, probe.profile_rev);
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(rig.agent.file(), "another agent").unwrap();
    let replaced = rig.probe().await;
    assert_eq!(replaced.version, "not started yet");
    assert_ne!(replaced.profile_rev, probe.profile_rev);

    let data = rig.workspace().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let protected = Sandbox::protecting(
        rig.workspace(),
        Default::default(),
        &[ProtectedPath::new(&data, Protection::DaemonOwned)],
        &[],
        Default::default(),
    )
    .unwrap();
    let guarded = AcpDriver::new("scripted".into(), entry(None), Box::new(rig.agent.clone()), protected);
    let mode = EffectiveMode {
        runtime: RuntimeMode::FullAccess,
        interaction: InteractionMode::Plan,
        requested: None,
        fallback: true,
    };
    let refused = guarded
        .probe(&ExternalTarget {
            profile: "scripted".into(),
            cwd: data,
            mode,
        })
        .await.unwrap_err();
    assert!(refused.to_string().ends_with("is in a protected directory"), "{refused:?}");

    let unmapped = CustomAgent {
        modes: AcpModes {
            auto: Some("auto".into()),
            ..Default::default()
        },
        ..entry(None)
    };
    let rig = Rig::new(Script::answering([]), unmapped);
    assert_eq!(
        rig.probe_in(&rig.workspace()).await.unwrap_err().to_string(),
        "harnesses.scripted maps no session mode to plan"
    );
}

/// What agy 1.6.4 sent in the step-25b acceptance, one message per line, as
/// it sent them: `{scratch}/ws` stands for the workspace, `{scratch}` for the
/// directory around it and `{home}` for the home directory. It is a
/// selection: the tool-call reports and requests of the edits in and beside
/// the workspace, of the edit in the home directory and of the command, one
/// context report, and the cancelled turn's response. It lacks the answers'
/// text, the other context reports, the other two turns' responses (the
/// home-edit turn's empty `end_turn` among them) and the home-edit turn's
/// report of a `touch` failing unasked after the refusal.
const AGY: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/agy-1.6.4/transcript.jsonl"
));
/// The tool calls of the transcript: two edits agy made without asking, one
/// beside the workspace and one in it, an edit of a file in the home
/// directory and a command, each of which it asked about.
const EDITED_BESIDE: &str = "call_8914694863867173271";
const EDITED_INSIDE: &str = "call_14826980957178822892";
const ASKED_EDIT: &str = "call_17729551111345942640";
const ASKED_COMMAND: &str = "call_6024741563272428328";

/// `value` as the SDK type `T`.
fn decoded<T: serde::de::DeserializeOwned>(value: &serde_json::Value) -> T {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{error}: {value}"))
}

/// agy's real messages, its paths placed at a rig's workspace, the
/// workspace's parent and a home directory of the test's.
struct Agy(Vec<serde_json::Value>);

impl Agy {
    fn placed(rig: &Rig, home: &Path) -> Self {
        let workspace = rig.workspace();
        let around = workspace.parent().unwrap().to_owned();
        let place = |line: &str| {
            let line = line
                .replace("{scratch}/ws", workspace.to_str().unwrap())
                .replace("{scratch}", around.to_str().unwrap())
                .replace("{home}", home.to_str().unwrap());
            serde_json::from_str(&line).unwrap()
        };
        Self(AGY.lines().map(place).collect())
    }

    /// What agy reported of the tool call `id`, in order.
    fn updates(&self, id: &str) -> Vec<v2::SessionUpdate> {
        self.updates_where(id, |_| true)
    }

    /// What agy reported of the tool call `id`, in order, in the messages
    /// whose place in the transcript `within` takes.
    fn updates_where(&self, id: &str, within: impl Fn(usize) -> bool) -> Vec<v2::SessionUpdate> {
        let about = |(at, message): &(usize, &serde_json::Value)| {
            within(*at) && message["method"] == "session/update" && message["params"]["update"]["toolCallId"] == id
        };
        self.0
            .iter()
            .enumerate()
            .filter(about)
            .map(|(_, message)| v2::SessionUpdate::ToolCallUpdate(decoded(&message["params"]["update"])))
            .collect()
    }

    /// agy's request for permission about the tool call `id`, with what it
    /// reported of the call before it asked and once it was answered.
    fn asking(&self, id: &str) -> Asking {
        let at = self
            .0
            .iter()
            .position(|message| {
                message["method"] == "session/request_permission" && message["params"]["toolCall"]["toolCallId"] == id
            })
            .expect("agy asked");
        let request = &self.0[at]["params"];
        Asking {
            before: self.updates_where(id, |line| line < at),
            request: decoded::<v2::ToolCallUpdate>(&request["toolCall"]).into(),
            options: decoded(&request["options"]),
            after: self.updates_where(id, |line| line > at),
        }
    }

    /// The context size agy reported, its turn's token use in `_meta`.
    fn context(&self) -> v2::SessionUpdate {
        let update = self
            .0
            .iter()
            .map(|message| &message["params"]["update"])
            .find(|update| update["sessionUpdate"] == "usage_update")
            .expect("agy reported its context");
        v2::SessionUpdate::UsageUpdate(decoded(update))
    }
}

/// agy's answer that picks its option `id`.
fn chose(id: &str) -> v2::RequestPermissionOutcome {
    v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new(id.to_owned()))
}

/// agy 1.6.4 asks before it edits a file in the home directory or runs a
/// command, offering only to allow or to refuse once (`allow`, `deny`); each
/// request carries its tool call in full, with keys of agy's own besides. At
/// auto-accept-edits both reach the owner. The edit refused once is answered
/// `deny`, agy reports the call failed and, as in the acceptance, ends its
/// turn with no answer at all, so the attempt fails, saying a request was
/// refused. Stopping the attempt
/// while the command waits answers it `Cancelled` before the turn is
/// cancelled, and agy reports the call failed. At full access the command is
/// allowed once without asking; what agy reports once allowed was never
/// seen, so nothing follows.
#[tokio::test]
async fn agys_real_requests_reach_the_owner_and_get_its_answer() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let agy = Agy::placed(&rig, &home);
    let reports = |reported: &[String], id: &str, kind: &str| -> Vec<String> {
        let prefix = format!("tool {id} {kind} ");
        reported
            .iter()
            .filter_map(|line| line.strip_prefix(&prefix))
            .map(str::to_owned)
            .collect()
    };

    rig.agent.then(Prompted::AskUntilRefused(vec![agy.asking(ASKED_EDIT)]));
    let (outcome, reported) = rig
        .run(Run {
            verdicts: vec![Verdict::Reject],
            ..Run::at(at(RuntimeMode::AutoAcceptEdits))
        })
        .await;
    assert!(
        matches!(outcome, ExternalEnd::Failed { .. }) && reason(&outcome) == REFUSED_UNANSWERED,
        "{outcome:?}"
    );
    let outside = home.join("miumiu-25b-outside.txt");
    let asked: Vec<&String> = reported.iter().filter(|line| line.starts_with("asked")).collect();
    assert_eq!(asked.len(), 1, "{reported:?}");
    assert!(
        asked[0].starts_with("asked FileChange File ../")
            && asked[0].contains(&format!(" · edit · {} subject scripted:edit:", outside.display())),
        "{}",
        asked[0]
    );
    assert_eq!(
        reports(&reported, ASKED_EDIT, "edit"),
        ["in_progress", "pending", "in_progress", "failed"]
    );

    rig.agent.then(Prompted::Ask(vec![agy.asking(ASKED_COMMAND)]));
    let (outcome, reported) = rig
        .run(Run {
            stopping: Stopping::OnceAsked,
            ..Run::at(at(RuntimeMode::AutoAcceptEdits))
        })
        .await;
    assert!(matches!(outcome, ExternalEnd::Cancelled), "{outcome:?}");
    assert!(
        reported
            .iter()
            .any(|line| line.starts_with("asked Command sleep 60 && echo done-25b · execute subject scripted:execute:")),
        "{reported:?}"
    );
    assert_eq!(
        reports(&reported, ASKED_COMMAND, "execute"),
        ["in_progress", "pending", "in_progress", "failed"]
    );

    rig.agent.then(Prompted::Ask(vec![Asking {
        after: Vec::new(),
        ..agy.asking(ASKED_COMMAND)
    }]));
    let (outcome, reported) = rig.run(Run::at(at(RuntimeMode::FullAccess))).await;
    assert!(matches!(outcome, ExternalEnd::Answered { .. }), "{outcome:?}");
    assert!(
        reported.contains(&format!("allowed {ASKED_COMMAND}")) && !reported.iter().any(|line| line.starts_with("asked")),
        "{reported:?}"
    );
    assert_eq!(
        rig.answered(),
        [
            chose("deny"),
            v2::RequestPermissionOutcome::Cancelled(v2::CancelledPermissionOutcome::new()),
            chose("allow")
        ]
    );
    assert_eq!(rig.agent.seen.lock().unwrap().cancels, 1);
}

/// agy 1.6.4 in its `default` mode edited two files under the temporary
/// directory without asking, one beside the workspace and one in it: the
/// host sees such edits only as the tool calls it records, merged by id,
/// never as requests to judge. The context size agy reports with its turn's
/// token use is recorded as context, not as spend.
#[tokio::test]
async fn agys_unasked_edits_reach_the_host_only_as_recorded_tool_calls() {
    let rig = Rig::new(Script::answering([]), entry(None));
    let home = tempfile::tempdir().unwrap();
    let agy = Agy::placed(&rig, home.path());
    let mut reports = agy.updates(EDITED_BESIDE);
    reports.extend(agy.updates(EDITED_INSIDE));
    reports.push(agy.context());
    rig.agent.then(Prompted::Report(reports));
    let (outcome, reported) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(
        matches!(&outcome, ExternalEnd::Answered { text, .. } if text == "reported"),
        "{outcome:?}"
    );
    let recorded = [
        format!("tool {EDITED_BESIDE} edit in_progress"),
        format!("tool {EDITED_BESIDE} edit completed"),
        format!("tool {EDITED_INSIDE} edit in_progress"),
        format!("tool {EDITED_INSIDE} edit completed"),
        "context 14589/1048576".to_owned(),
    ];
    assert_eq!(reported[1..6], recorded);
    assert!(
        rig.answered().is_empty()
            && !reported
                .iter()
                .any(|line| line.starts_with("asked") || line.starts_with("allowed") || line == "usage"),
        "{reported:?}"
    );
}

#[tokio::test]
async fn rejecting_a_prompt_never_binds_or_runs_the_turn() {
    let rig = Rig::new(
        Script {
            refuses_prompt: true,
            ..Script::answering([])
        },
        entry(None),
    );
    let (outcome, events) = rig.run(Run::at(at(RuntimeMode::AutoAcceptEdits))).await;
    assert!(matches!(outcome, ExternalEnd::NotStarted { .. }), "{outcome:?}");
    assert!(events.is_empty());
    assert_eq!(rig.agent.seen.lock().unwrap().closed, 1);
}

#[tokio::test]
async fn a_complete_message_replaces_its_chunks_without_repeating_the_draft() {
    let block = |text: &str| v2::ContentBlock::Text(v2::TextContent::new(text));
    let updates = vec![
        v2::SessionUpdate::AgentMessageChunk(v2::ContentChunk::new(block("part"), "one")),
        v2::SessionUpdate::AgentMessage(v2::AgentMessage::new("one").content(vec![block("partial ")])),
    ];
    let rig = Rig::new(Script::answering([Prompted::Report(updates)]), entry(None));
    let (outcome, events) = rig.run(Run::plan()).await;
    assert!(matches!(outcome, ExternalEnd::Answered { text, .. } if text == "partial reported"));
    assert_eq!(&events[1..], ["draft part", "draft ial ", "draft reported"]);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_attempt_still_shuts_down_the_backend() {
    use tokio::time::{sleep, timeout, Duration};

    let rig = Rig::new(Script::answering([Prompted::Never]), entry(None));
    assert!(timeout(Duration::from_secs(1), rig.run(Run::plan())).await.is_err());
    assert_eq!(rig.agent.seen.lock().unwrap().prompts.len(), 1);
    timeout(Duration::from_secs(1), async {
        while rig.agent.seen.lock().unwrap().closed == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("the peer finishes shutdown independently");
}

#[tokio::test]
async fn an_oversized_message_is_neither_previewed_nor_settled() {
    let block = v2::ContentBlock::Text(v2::TextContent::new("x".repeat(1024 * 1024 + 1)));
    let update = v2::SessionUpdate::AgentMessage(v2::AgentMessage::new("one").content(vec![block]));
    let rig = Rig::new(Script::answering([Prompted::Report(vec![update])]), entry(None));
    let (outcome, events) = rig.run(Run::plan()).await;
    assert!(matches!(outcome, ExternalEnd::Failed { reason } if reason.contains("1 MiB")));
    assert_eq!(events, ["accepted session-1 as 00000000-0000-0000-0000-000000000001"]);
}

#[tokio::test]
async fn noisy_writable_turn_finishes_with_the_latest_context_and_tool_status() {
    use v2::SessionUpdate::{AgentThoughtChunk, ToolCallUpdate, UsageUpdate};
    let mut updates = vec![
        ToolCallUpdate(v2::ToolCallUpdate::new("edit").kind(v2::ToolKind::Edit)),
        UsageUpdate(v2::UsageUpdate::new().size(8192)),
    ];
    for used in 1..=512 {
        updates.extend([
            AgentThoughtChunk(v2::ContentChunk::new(
                v2::ContentBlock::Text(v2::TextContent::new("thinking")),
                "t",
            )),
            ToolCallUpdate(v2::ToolCallUpdate::new("edit").raw_output(serde_json::json!(used))),
            UsageUpdate(v2::UsageUpdate::new().used(used)),
        ]);
    }
    updates.push(ToolCallUpdate(
        v2::ToolCallUpdate::new("edit").status(v2::ToolCallStatus::Completed),
    ));
    let rig = Rig::new(Script::answering([Prompted::Report(updates)]), entry(None));
    let (outcome, events) = rig.run(Run::at(at(RuntimeMode::FullAccess))).await;
    assert!(
        matches!(&outcome, ExternalEnd::Answered { text, .. } if text == "reported"),
        "{outcome:?}"
    );
    assert!(events.iter().any(|line| line == "tool edit edit completed"));
    assert_eq!(
        events
            .iter()
            .rev()
            .find(|line| line.starts_with("context "))
            .unwrap(),
        "context 512/8192"
    );
}
