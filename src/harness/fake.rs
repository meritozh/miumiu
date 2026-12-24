//! A scripted harness driver, the fourth adapter of `HarnessDriver`: tests run
//! attempts through the coordinator on it, with no process behind it.
use super::{
    driver::{DriverEvent, DriverInput, DriverInputKind, DriverModes, DriverOutcome, DriverTraits, DriverTurn, HarnessDriver, Probe, ProbeTarget, WorkspaceNeed},
    drivers::NativeBinding,
    ledger::{AttemptKey, AttemptRecord},
    RoutingDecision,
};
use anyhow::{anyhow, bail, Context, Result};
use miumiu_contracts::permission::{RuntimeMode, RuntimeModes};
use std::{collections::VecDeque, sync::Mutex};
use tokio::sync::Notify;

/// Outside the daemon, given the disclosed text, with or without a workspace:
/// admitted to any turn in plan, observable after a restart. A fake that
/// `writes` runs every runtime mode too.
pub(crate) const TRAITS: DriverTraits = DriverTraits {
    in_process: false,
    observable: true,
    meters_model_calls: false,
    input: DriverInputKind::DisclosedText,
    workspace: WorkspaceNeed::Optional,
    resumes_native_thread: true,
    modes: DriverModes::PlanOnly,
    needs_shell: false,
};

/// What one attempt on the fake does, in order, and how it ends.
pub(crate) struct Script {
    pub steps: Vec<Step>,
    pub ending: Ending,
}

pub(crate) enum Step {
    /// Reports the native turn the attempt runs as (`FakeDriver::binding`).
    Accept,
    /// Reports the tokens the attempt used so far.
    Usage { input_tokens: u64, output_tokens: u64 },
    /// Reports more of the answer's text, for the turn's live preview.
    Draft(String),
    /// Hands the host `text` as a page of `PAGE_PATH` at `commit` that it is
    /// about to read, and waits for the host's answer (`Ran::evidence`).
    Evidence { commit: String, text: String },
    /// Tells the test it got here (`reached`), then waits for `resume`.
    Pause,
    /// Waits until the host cancels the attempt's stop.
    AwaitStop,
    /// Changes the world while the attempt runs.
    Act(Box<dyn FnOnce() + Send>),
}

#[derive(Clone)]
pub(crate) enum Ending {
    /// Answers with this text, bound to the attempt's native turn.
    Answer(String),
    Outcome(DriverOutcome),
}

/// The file every page of evidence the fake hands the host is read from.
pub(crate) const PAGE_PATH: &str = "value.txt";

/// What the fake was given and saw of one attempt it ran.
pub(crate) struct Ran {
    pub prompt: String,
    /// Whether the host had cancelled the attempt's stop when it ended.
    pub stopped: bool,
    /// What the host answered to each page of evidence, in order.
    pub evidence: Vec<std::result::Result<(), String>>,
}

pub(crate) struct FakeDriver {
    id: &'static str,
    traits: DriverTraits,
    scripts: Mutex<VecDeque<Script>>,
    observed: Mutex<Option<Ending>>,
    pub reached: Notify,
    pub resume: Notify,
    pub runs: Mutex<Vec<Ran>>,
}

impl FakeDriver {
    /// A fake registered as `id` that runs `scripts`, one per attempt, in order.
    pub(crate) fn new(id: &'static str, scripts: impl IntoIterator<Item = Script>) -> Self {
        Self {
            id,
            traits: TRAITS,
            scripts: Mutex::new(scripts.into_iter().collect()),
            observed: Mutex::new(None),
            reached: Notify::new(),
            resume: Notify::new(),
            runs: Mutex::new(Vec::new()),
        }
    }

    /// The same fake, running every runtime mode as well as plan, so an
    /// attempt on it may have changed things (`AttemptEffects::MayWrite`)
    /// outside plan.
    pub(crate) fn writes(mut self) -> Self {
        self.traits.modes = DriverModes::Runtime(RuntimeModes::of(&RuntimeMode::ALL));
        self
    }

    /// Runs `script` after the scripts it was given.
    pub(crate) fn push(&self, script: Script) {
        self.scripts.lock().unwrap().push_back(script);
    }

    /// What `observe` reports of any attempt from now on: an answer is bound
    /// to the native turn the attempt was accepted as.
    pub(crate) fn observes(&self, ending: Ending) {
        *self.observed.lock().unwrap() = Some(ending);
    }

    /// The native turn an attempt on the fake runs as.
    pub(crate) fn binding(key: &AttemptKey, decision: &RoutingDecision) -> NativeBinding {
        NativeBinding {
            native_thread_id: "fake-thread".into(),
            turn_id: key.attempt_id.clone(),
            profile_rev: decision.profile_rev.clone().unwrap_or_default(),
            storage_id: "0".repeat(64),
        }
    }
}

#[async_trait::async_trait]
impl HarnessDriver for FakeDriver {
    fn id(&self) -> &str {
        self.id
    }

    fn traits(&self) -> &DriverTraits {
        &self.traits
    }

    /// Available on any candidate; it reads whatever commit the host pinned.
    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        Probe {
            available: true,
            reason: None,
            version: "fake-1".into(),
            profile_rev: format!("{}-rev", self.id),
            checkout_rev: target.pinned_checkout.map(str::to_owned),
            model: None,
        }
    }

    async fn run(&self, turn: DriverTurn<'_>) -> Result<DriverOutcome> {
        let DriverInput::Disclosed { package, .. } = turn.input else {
            bail!("the fake takes only disclosed text")
        };
        let (stop, events) = (turn.stop, turn.events);
        let script = self.scripts.lock().unwrap().pop_front().context("the fake has no script left")?;
        let binding = Self::binding(turn.key, turn.decision);
        let report = |event| async { events.send(event).await.map_err(|_| anyhow!("the host stopped listening")) };
        let mut evidence = Vec::new();
        for step in script.steps {
            match step {
                Step::Accept => report(DriverEvent::Accepted { binding: binding.clone() }).await?,
                Step::Usage { input_tokens, output_tokens } => report(DriverEvent::Usage { input_tokens, output_tokens }).await?,
                Step::Draft(text) => report(DriverEvent::Draft { text }).await?,
                Step::Evidence { commit, text } => {
                    let (ack, answer) = tokio::sync::oneshot::channel();
                    let page = DriverEvent::Evidence { path: PAGE_PATH.into(), commit, blob: "fake-blob".into(), offset: 0, text, ack };
                    report(page).await?;
                    evidence.push(answer.await.context("the host dropped the page")?);
                }
                Step::Pause => {
                    self.reached.notify_one();
                    self.resume.notified().await;
                }
                Step::AwaitStop => stop.cancelled().await,
                Step::Act(act) => act(),
            }
        }
        self.runs.lock().unwrap().push(Ran { prompt: package.prompt.clone(), stopped: stop.is_cancelled(), evidence });
        Ok(match script.ending {
            Ending::Answer(text) => DriverOutcome::Answered { text, binding },
            Ending::Outcome(outcome) => outcome,
        })
    }

    async fn observe(&self, attempt: &AttemptRecord) -> Option<DriverOutcome> {
        let ending = self.observed.lock().unwrap().clone()?;
        Some(match ending {
            Ending::Answer(text) => DriverOutcome::Answered { text, binding: attempt.native.clone()? },
            Ending::Outcome(outcome) => outcome,
        })
    }
}
