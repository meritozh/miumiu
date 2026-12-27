//! Execution ownership, dispatch, streaming, and recovery live here while
//! drivers run outside MMDB transactions.
use super::{
    disclosure::Package,
    draft::DraftWriter,
    driver::{AskedApproval, DriverEvent, DriverInput, DriverInputKind, DriverOutcome, DriverTurn, Drivers, HarnessDriver, Verdict},
    drivers::NativeBinding,
    ledger::*,
    permission::{approval_expiry, Reach},
    routing::{HarnessRouter, Requirements},
    Candidate, HarnessSelection, RoutingDecision,
};
use miumiu_contracts::harness::{SessionHarness, SessionHarnessUpdate};
use crate::{
    agent::{
        core::{Agent, AgentTurn},
        types::{AgentEvent, TokenUsage},
    },
    features::FeatureSnapshot,
    llm::types::ChatContentPart,
    runtime::{
        context::{ContextCoordinator, ContextTurn},
        conversation::ConversationTurnRecord,
        run::{RunContext, RunEngine},
        store::RuntimeStore,
    },
};
use anyhow::{ensure, Context, Result};
use mmdb::Actor;
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Each chat session's `SessionHarness`, by session id.
const SESSIONS: &str = "runtime.session_harness_v1";

pub struct AttemptCoordinator {
    pub(super) registry: HarnessRouter,
    ledger: AttemptLedger,
    pub(super) drafts: super::draft::LiveDrafts,
    pub(super) store: Arc<RuntimeStore>,
    pub(super) context: std::sync::OnceLock<std::sync::Weak<ContextCoordinator>>,
    /// The decided attempts whose outcome this process could not yet bring
    /// into their turns.
    pub(super) projections: super::projection_retry::ProjectionRetry,
    standing_orders: String,
}

pub(crate) struct TurnRequest<'a> {
    pub selection: HarnessSelection,
    pub chat_workspace_root: Option<PathBuf>,
    pub run: RunContext,
    pub turn: &'a AgentTurn,
    pub agent: &'a Agent,
    pub context: Arc<ContextTurn>,
    pub canonical: &'a [ChatContentPart],
    pub model_parts: Vec<ChatContentPart>,
    /// What a builtin attempt's model sees ahead of the user's words and
    /// history never keeps, rendered by the caller.
    pub prefixes: Vec<ChatContentPart>,
    /// Whether a builtin attempt adds recalled memories after `prefixes`;
    /// whether personal ones go depends on the model of the profile chosen.
    /// A chat turn's only, like `prefixes`.
    pub recall_memory: bool,
    /// Present only for a child call.
    pub parent: Option<TurnParent>,
}

/// What a child call's turn takes from the parent that made the call.
#[derive(Clone)]
pub(crate) struct TurnParent {
    /// The mode the parent runs at: the turn's attempts run within it.
    pub mode: miumiu_contracts::permission::EffectiveMode,
    /// The parent attempt, which waits for the call, so the turn's attempts
    /// work beside its lease; none when no attempt made the call.
    pub attempt: Option<AttemptKey>,
    /// The session at the top of the turn's chain of child sessions: the
    /// owner answers the turn's requests there, so what the owner accepts
    /// for the session there covers the turn's attempts.
    pub root_session: String,
}

/// One committed attempt, as the host runs and settles it: the turn it runs
/// for, the routing decision it was admitted on, the package that
/// authorizes what it was given, and what of the turn its driver is given.
struct Committed<'a> {
    req: &'a TurnRequest<'a>,
    decision: &'a RoutingDecision,
    key: &'a AttemptKey,
    package: &'a Package,
    input: DriverInputKind,
    /// The mode it was dispatched at.
    mode: miumiu_contracts::permission::EffectiveMode,
}

/// A request a driver put to the owner that waits for an answer.
struct Asked {
    id: String,
    digest: String,
    expires_at_ms: i64,
    answer: tokio::sync::oneshot::Sender<Verdict>,
}

impl Committed<'_> {
    /// Whether the driver is given the package's text. The package's
    /// authority then bounds the whole attempt: the pump stops the driver
    /// once the disclosure changed, and whatever the driver says it settled
    /// on settles only while the package still validates. A driver in the
    /// session window reads history through guards of its own.
    fn disclosed(&self) -> bool {
        self.input == DriverInputKind::DisclosedText
    }
}

/// What a driver said when it returned, and the usage it reported before.
struct Ended {
    outcome: DriverOutcome,
    usage: Option<TokenUsage>,
}

/// Waits for the next change to the ledger, or for `clock`'s next tick.
async fn watch_tick(ledger: &AttemptLedger, clock: &mut tokio::time::Interval) {
    tokio::select! {
        _ = ledger.notified() => {}
        _ = clock.tick() => {}
    }
}

fn validate_guard(
    coord: &ContextCoordinator,
    run: Option<&RunContext>,
    pins: &[mmdb::context::RecordPin],
    epoch: Option<u64>,
) -> Result<()> {
    let store = coord.database.context(coord.access(run, Actor::System))?;
    let _sources = store.validate_current_guard(pins, None, epoch)?;
    Ok(())
}

impl AttemptCoordinator {
    pub(crate) fn new(
        store: Arc<RuntimeStore>,
        ledger: AttemptLedger,
        drivers: Drivers,
        workspace: PathBuf,
        features: &FeatureSnapshot,
        budget: bool,
        ceiling: miumiu_contracts::permission::RuntimeMode,
        orders: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry: HarnessRouter {
                state: store.shared_state(),
                components: Default::default(),
                drivers,
                workspace,
                read_feature: features.contains_feature_id(crate::features::WORKSPACE_READ),
                reach: Reach::of(features),
                hard_chat_budget: budget,
                ceiling,
            },
            drafts: Default::default(),
            ledger,
            store,
            context: Default::default(),
            projections: Default::default(),
            standing_orders: orders,
        })
    }

    pub(crate) fn configure(
        &self,
        router: Arc<crate::llm::router::LlmRouter>,
        tools: Arc<crate::tools::registry::ToolRegistry>,
        features: FeatureSnapshot,
        advise: bool,
    ) {
        self.registry.components.get_or_init(|| super::routing::Components {
            model: router,
            tools,
            features,
            advise,
        });
    }

    fn known(&self, id: &str) -> Result<bool> {
        Ok(self.registry.drivers.routes(id)
            || super::routing::catalog(self.store.state())?.0.contains_key(id))
    }

    pub fn ledger(&self) -> &AttemptLedger { &self.ledger }

    /// The chat session's own harness settings.
    pub fn session_harness(&self, session: &str) -> Result<SessionHarness> {
        self.store.assert_chat_session(session)?;
        Ok(match self.store.state().get(SESSIONS, session)? {
            Some(entry) => serde_json::from_value(entry.value)?,
            None => SessionHarness::default(),
        })
    }

    /// Changes the chat session's harness settings, its preferred profile
    /// and the modes its turns ask for when they name none, as `update` says;
    /// the settings it leaves out stay. A profile the update names must be
    /// known; the one it keeps need not be, so the modes still change after
    /// the preferred driver was disabled. Returns the settings saved.
    pub fn update_session_harness(&self, session: &str, update: SessionHarnessUpdate) -> Result<SessionHarness> {
        let current = self.session_harness(session)?;
        if let Some(Some(id)) = &update.preference {
            ensure!(self.known(id)?, "unknown harness profile");
        }
        let settings = update.apply(current);
        self.store.state().put(SESSIONS, session, serde_json::to_value(&settings)?)?;
        Ok(settings)
    }

    pub async fn candidates(&self, selection: &HarnessSelection) -> RoutingDecision {
        self.registry
            .evaluate(
                selection,
                Requirements {
                    chat_workspace_root: None,
                    hard_model_budget: self.registry.hard_chat_budget,
                    external_exclusion: None,
                    recent_success: None,
                    parent_mode: None,
                    reach: self.registry.reach,
                },
            )
            .await
    }

    pub async fn control(&self, key: &AttemptKey, command: &ControlCommand) -> Result<ControlReceipt> {
        let preflight = if let ControlAction::Handoff { profile_id, .. } = &command.action {
            self.preflight_handoff(key, command, profile_id).await?
        } else {
            None
        };
        let receipt = self.ledger.control_preflight(key, command, preflight)?;
        if matches!(command.action, ControlAction::Reconcile { .. } | ControlAction::Cancel)
            && receipt.status == ControlStatus::Accepted
            && self.ledger.current(&key.run_id)?.is_some_and(|a| a.phase.is_terminal() && a.handoff.is_none())
        {
            self.project_reconciliation(key).await?;
        }
        Ok(receipt)
    }

    pub(super) fn admit_candidate<'a>(
        &self,
        decision: &'a RoutingDecision,
        previous: Option<&AttemptRecord>,
        scope: &mut AttemptScope,
        required_profile: Option<&str>,
        check_handoff_rev: bool,
    ) -> Result<&'a Candidate> {
        let target = required_profile.or(decision.selected.as_deref());
        let selected = decision
            .candidates
            .iter()
            .find(|c| {
                Some(c.profile_id.as_str()) == target
                    && (required_profile.is_none()
                        || (c.available && decision.selected.as_deref() == Some(c.profile_id.as_str())))
            })
            .context(if required_profile.is_some() { "target is ineligible" } else { "missing chosen profile" })?;
        if let Some(prior) = previous {
            AttemptScope::check_binding(prior, decision, selected)?;
            if check_handoff_rev {
                ensure!(
                    prior.handoff.as_ref().and_then(|h| h.profile_revision.as_deref()) == Some(&selected.profile_rev),
                    "handoff target profile revision changed"
                );
            }
        }
        scope.narrow(selected, self.registry.drivers.for_profile(&selected.profile_id).traits())?;
        Ok(selected)
    }

    /// Runs the turn's attempts, handing off from one to the next, and
    /// projects the last into the turn. The turn record comes back when the
    /// host wrote an answer into it; a builtin attempt writes its turn
    /// through ContextTurn as it runs.
    pub(crate) async fn execute(&self, mut req: TurnRequest<'_>) -> Result<Option<ConversationTurnRecord>> {
        if req.parent.is_none() {
            // A chat turn asks what its session asks, where it names nothing
            // itself; a topic follows its session. A child call asks only
            // what its caller named, within its parent's mode.
            let session = self.session_harness(&req.run.session_id)?;
            let selection = &mut req.selection;
            selection.preference = selection.preference.take().or(session.preference);
            selection.runtime_mode = selection.runtime_mode.or(session.runtime_mode);
            selection.interaction_mode = selection.interaction_mode.or(session.interaction_mode);
        }
        let recent = self.ledger.recent_success(&req.run.session_id)?;
        let recent_id = recent.as_ref().and_then(|r| r.decision.selected.as_deref());
        let mut prior: Option<AttemptRecord> = None;
        let mut refreshes = 0;
        loop {
            ensure!(!req.turn.is_aborted(), "turn cancelled before dispatch");
            let exclusion = req.canonical
                .iter()
                .any(|p| !matches!(p, ChatContentPart::Text { .. }))
                .then_some("unsupported input kind");
            let inherited = prior.as_ref().map(|a| AttemptScope::after(self.ledger(), a));
            if let Some(grant) = &inherited {
                super::routing::ask_within(&mut req.selection, &grant.mode);
            }
            let agent_budget = req.agent.run_budget();
            let hard_budget = self.registry.hard_chat_budget
                || inherited.as_ref().is_some_and(|g| g.hard())
                || agent_budget.max_total_tokens.is_some()
                || agent_budget.max_model_iterations.is_some();
            let mut decision = self
                .registry
                .evaluate(
                    &req.selection,
                    Requirements {
                        chat_workspace_root: req.chat_workspace_root.as_deref(),
                        hard_model_budget: hard_budget,
                        external_exclusion: exclusion,
                        recent_success: recent_id,
                        parent_mode: req.parent.as_ref().map(|p| &p.mode),
                        reach: Reach::of(req.agent.features()),
                    },
                )
                .await;
            self.registry.advise(&mut decision, hard_budget).await;
            let Some(id) = decision.selected.as_deref() else {
                self.ledger.blocked(&req.run, decision.clone())?;
                anyhow::bail!("harness admission blocked: {}", decision.reason);
            };
            let driver = self.registry.drivers.for_profile(id);
            let traits = *driver.traits();
            let mut scope = inherited.unwrap_or_else(|| AttemptScope::initial_grant(&req, &decision, exclusion));
            let selected = self.admit_candidate(
                &decision,
                prior.as_ref(),
                &mut scope,
                None,
                true,
            )?;
            let orders_digest = self.orders_digest(&req.selection);
            let (mut package, resume) = match traits.input {
                DriverInputKind::DisclosedText => {
                    let continuation = recent.as_ref().filter(|last| {
                        prior.is_none()
                            && req.parent.is_none()
                            && driver.resumes_in(&scope.mode)
                            && last.can_continue_chat(&req, &decision, selected, orders_digest.as_deref())
                    });
                    Package::chat(&req.context, &req.selection, &self.standing_orders, req.canonical, continuation).await?
                }
                DriverInputKind::SessionWindow => (
                    Package {
                        epoch: req.context.coordinator.availability_epoch().await?,
                        sources: vec![req.context.user.pin.clone()],
                        prompt: String::new(),
                    },
                    None,
                ),
            };
            if let Some(previous) = &prior {
                let note = package.transfer(&self.ledger, previous, traits.input)?;
                match traits.input {
                    DriverInputKind::DisclosedText => package.prompt.push_str(&note),
                    DriverInputKind::SessionWindow => {
                        req.context.add_context_sources(package.sources.clone()).await?;
                        req.model_parts.push(ChatContentPart::text(note));
                    }
                }
            }
            scope.bind_attempt(&req, selected, &decision, &package, &traits, orders_digest)?;
            let attempt = {
                validate_guard(&req.context.coordinator, Some(&req.run), &package.sources, Some(package.epoch))?;
                ensure!(!req.turn.is_aborted(), "turn cancelled before dispatch");
                match self.ledger.dispatch(&req.run, prior.as_ref().map(|p| &p.key), decision.clone(), scope) {
                    Ok(attempt) => attempt,
                    Err(error) => {
                        if error.is::<super::routing::ProfileChanged>() && refreshes < 2 {
                            refreshes += 1;
                            continue;
                        }
                        if let Some(conflict) = error.downcast_ref::<LeaseConflict>() {
                            decision.reason = conflict.reason.into();
                            decision.selected = None;
                            decision.profile_rev = None;
                            self.ledger.blocked(&req.run, decision.clone())?;
                        }
                        return Err(error);
                    }
                }
            };
            let key = &attempt.key;
            let execution = if self.should_stop(&req, key)? {
                self.ledger.finish(
                    key,
                    AttemptPhase::Cancelled,
                    AttemptReport { not_started: true, ..AttemptReport::error("cancelled before dispatch") },
                )
            } else {
                let at = Committed { req: &req, decision: &decision, key, package: &package, input: traits.input, mode: attempt.scope.mode };
                Box::pin(self.run_attempt(&at, driver, resume)).await
            };
            let record = match execution {
                Ok(record) => record,
                Err(e) => {
                    let current = self.ledger.current(&key.run_id)?.context("attempt missing")?;
                    if !current.phase.is_terminal() {
                        let never_started = traits.in_process && current.phase == AttemptPhase::Dispatching;
                        let phase = if never_started { AttemptPhase::Failed } else { AttemptPhase::NeedsReconciliation };
                        self.ledger.finish(
                            key,
                            phase,
                            AttemptReport { not_started: never_started, ..AttemptReport::error(e.to_string()) },
                        )?;
                    }
                    return Err(e);
                }
            };
            if record.phase.is_terminal() {
                if let Some(handoff) = &record.handoff {
                    ensure!(key.fence < 16, "handoff limit reached");
                    req.selection.fixed = Some(handoff.profile_id.clone());
                    prior = Some(record);
                    continue;
                }
            }
            return self.conclude(&req, &record).await;
        }
    }

    /// End the turn with the same projection as replay. The builtin's
    /// terminal event is visible even on failure, its answer only on success.
    async fn conclude(&self, req: &TurnRequest<'_>, record: &AttemptRecord) -> Result<Option<ConversationTurnRecord>> {
        let projection = record.report.as_ref().and_then(|r| r.projection);
        let live = || LiveTurn { context: &req.context, turn: req.turn };
        if record.phase != AttemptPhase::Settled {
            if record.phase.is_terminal() && projection == Some(OutcomeProjection::Live) {
                self.ledger.project(&req.context.coordinator, &req.run, record, Some(live())).await?;
            }
            let detail = record.report.as_ref().and_then(|r| r.error.as_deref()).unwrap_or("driver stopped");
            anyhow::bail!("harness {:?}: {}", record.phase, detail)
        }
        self.ledger.project(&req.context.coordinator, &req.run, record, Some(live())).await
    }

    /// Runs the committed attempt on `driver`, given the turn as its `input`
    /// trait asks, and ends the attempt as its outcome settles.
    async fn run_attempt(&self, at: &Committed<'_>, driver: &dyn HarnessDriver, resume: Option<NativeBinding>) -> Result<AttemptRecord> {
        let continuing = resume.is_some();
        let stop_requested = || self.should_stop(at.req, at.key);
        let input = match at.input {
            DriverInputKind::SessionWindow => DriverInput::Local { request: at.req, stop_requested: &stop_requested },
            DriverInputKind::DisclosedText => DriverInput::Disclosed { package: at.package, resume, reach: Reach::of(at.req.agent.features()) },
        };
        let ended = self.pump(at, driver, input).await?;
        let (phase, report) = if continuing && matches!(ended.outcome, DriverOutcome::ResumeRefused { .. }) {
            match self.fresh_chat_package(at).await {
                Ok(Some(package)) => {
                    let fresh = Committed { package: &package, ..*at };
                    let input = DriverInput::Disclosed { package: &package, resume: None, reach: Reach::of(at.req.agent.features()) };
                    let ended = self.pump(&fresh, driver, input).await?;
                    self.settle(&fresh, ended).await?
                }
                Ok(None) => (AttemptPhase::Cancelled, AttemptReport { not_started: true, ..AttemptReport::error("cancelled before fresh chat") }),
                Err(error) => (AttemptPhase::Failed, AttemptReport { not_started: true, ..AttemptReport::error(error.to_string()) }),
            }
        } else {
            self.settle(at, ended).await?
        };
        self.ledger.finish(at.key, phase, report)
    }

    async fn fresh_chat_package(&self, at: &Committed<'_>) -> Result<Option<Package>> {
        let req = at.req;
        if self.should_stop(req, at.key)? {
            return Ok(None);
        }
        let (package, _) = Package::chat(&req.context, &req.selection, &self.standing_orders, req.canonical, None).await?;
        validate_guard(&req.context.coordinator, Some(&req.run), &package.sources, Some(package.epoch))?;
        self.ledger.resume_refused(at.key, &package)?;
        Ok((!self.should_stop(req, at.key)?).then_some(package))
    }

    /// Runs `driver` on the attempt and takes in what it reports until it
    /// returns, checking on every ledger notification and every 100 ms
    /// whether to stop it and whether the owner answered what it asked. A
    /// report the host could not take in, or a check that failed, stops the
    /// driver and fails the attempt whatever the driver then says.
    async fn pump(&self, at: &Committed<'_>, driver: &dyn HarnessDriver, input: DriverInput<'_>) -> Result<Ended> {
        let stop = CancellationToken::new();
        let (events, mut rx) = mpsc::channel(32);
        let task = driver.run(DriverTurn { key: at.key, decision: at.decision, input, stop: stop.clone(), events, mode: at.mode });
        tokio::pin!(task);
        let mut draft = self.drafts.open(at.key);
        let (mut usage, mut outcome, mut events_open, mut ingress_error) = (None, None, true, None);
        let mut asked = Vec::new();
        let mut clock = tokio::time::interval(Duration::from_millis(100));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while outcome.is_none() || events_open {
            let taken = tokio::select! {
                event = rx.recv(), if events_open => match event {
                    Some(event) => self.take_in(at, event, &stop, &mut draft, &mut usage, &mut asked),
                    None => {
                        events_open = false;
                        Ok(())
                    }
                },
                result = &mut task, if outcome.is_none() => {
                    outcome = Some(result);
                    Ok(())
                }
                _ = watch_tick(&self.ledger, &mut clock), if outcome.is_none() => match self.answer_asked(at, &mut asked) {
                    Ok(()) => self.check(at, &stop, &mut draft).await,
                    Err(error) => Err(error),
                },
            };
            if let Err(error) = taken {
                stop.cancel();
                ingress_error = Some(error);
            }
        }
        if let Some(error) = ingress_error {
            return Err(error);
        }
        Ok(Ended { outcome: outcome.context("driver outcome missing")??, usage })
    }

    /// Takes in one report of the running driver: records its acceptance,
    /// appends to the live draft until stopped, keeps the latest usage,
    /// records its tool calls, context size and the requests it answered,
    /// puts what it asks to the owner, and records a widened mode.
    fn take_in(
        &self,
        at: &Committed<'_>,
        event: DriverEvent,
        stop: &CancellationToken,
        draft: &mut DraftWriter<'_>,
        usage: &mut Option<TokenUsage>,
        asked: &mut Vec<Asked>,
    ) -> Result<()> {
        match event {
            DriverEvent::Accepted { binding } => self.ledger.accepted(at.key, Some(binding)).map(drop),
            DriverEvent::Draft { text } => {
                if !stop.is_cancelled() {
                    draft.append(&text);
                }
                Ok(())
            }
            DriverEvent::Usage { input_tokens, output_tokens } => {
                *usage = Some(TokenUsage { input_tokens, output_tokens, total_tokens: input_tokens.saturating_add(output_tokens), ..Default::default() });
                Ok(())
            }
            DriverEvent::Activity { call } => self.ledger.record_tool_call(at.key, &call),
            DriverEvent::ContextUsage { used, size } => {
                self.ledger.record_event(at.key, "context", "context_usage", json!({ "used": used, "size": size })).map(drop)
            }
            DriverEvent::Decided { id, description, allowed } => {
                let source = format!("permission/{}", blake3::hash(id.as_bytes()).to_hex());
                let payload = json!({ "id": id, "description": description, "answer": if allowed { "allowed" } else { "refused" } });
                self.ledger.record_event(at.key, &source, "external_permission", payload).map(drop)
            }
            DriverEvent::Approval { request, answer } => self.ask_owner(at, request, answer, asked),
            DriverEvent::Widened { reason } => self.ledger.widened(at.key, &reason),
        }
    }

    /// Puts what a driver asks to the owner: what the owner accepted for the
    /// rest of the session is allowed at once, without asking; otherwise the
    /// request waits in the attempt's approvals until the owner decides, it
    /// expires, or the attempt stops (`answer_asked`). An attempt that no
    /// longer runs has its driver's request cancelled.
    fn ask_owner(&self, at: &Committed<'_>, request: AskedApproval, answer: tokio::sync::oneshot::Sender<Verdict>, asked: &mut Vec<Asked>) -> Result<()> {
        let record = self.ledger.current(&at.key.run_id)?.context("attempt missing")?;
        if record.key != *at.key || record.phase != AttemptPhase::Running {
            let _ = answer.send(Verdict::Cancel);
            return Ok(());
        }
        if self.ledger.session_consents(record.root_session(), &request.subject)? {
            let payload = json!({ "id": request.id, "description": request.description, "answer": "accepted for the session" });
            self.ledger.record_event(at.key, &format!("permission/{}", request.id), "external_permission", payload)?;
            let _ = answer.send(Verdict::Allow);
            return Ok(());
        }
        let expires_at_ms = approval_expiry(chrono::Utc::now().timestamp_millis(), record.scope.deadline_ms);
        let approval = ApprovalRequest {
            id: &request.id,
            digest: &request.digest,
            kind: request.kind,
            subject: &request.subject,
            description: &request.description,
            expires_at_ms,
        };
        if let Err(error) = self.ledger.request_approval(at.key, &approval) {
            // The attempt stopped meanwhile: nobody is left to ask.
            let running = self.ledger.current(&at.key.run_id)?.is_some_and(|a| a.key == *at.key && a.phase == AttemptPhase::Running);
            if running {
                return Err(error);
            }
            let _ = answer.send(Verdict::Cancel);
            return Ok(());
        }
        asked.push(Asked { id: request.id, digest: request.digest, expires_at_ms, answer });
        Ok(())
    }

    /// Answers each request a driver put to the owner that no longer waits:
    /// accepted, it is handed over and allowed once; declined, refused once;
    /// cancelled by the owner, or left behind by an attempt that stopped or
    /// moved on, cancelled. One left unanswered past its expiry is declined.
    fn answer_asked(&self, at: &Committed<'_>, asked: &mut Vec<Asked>) -> Result<()> {
        if asked.is_empty() {
            return Ok(());
        }
        let record = self.ledger.current(&at.key.run_id)?.filter(|a| a.key == *at.key);
        let now = chrono::Utc::now().timestamp_millis();
        for waiting in std::mem::take(asked) {
            let approval = record.as_ref().and_then(|a| a.approvals.iter().find(|g| g.approval_id == waiting.id));
            let verdict = match approval.map(|g| (g.phase, g.decision)) {
                Some((ApprovalPhase::Pending, _)) if now >= waiting.expires_at_ms => {
                    self.ledger.invalidate_approval(at.key, &waiting.id, &waiting.digest, "expired")?;
                    Verdict::Reject
                }
                Some((ApprovalPhase::Pending, _)) => {
                    asked.push(waiting);
                    continue;
                }
                Some((ApprovalPhase::Approved, _)) if self.ledger.hand_over_approval(at.key, &waiting.id, &waiting.digest)? => Verdict::Allow,
                Some((ApprovalPhase::Denied, Some(miumiu_contracts::permission::ApprovalDecision::Cancel))) => Verdict::Cancel,
                Some((ApprovalPhase::Denied, _)) => Verdict::Reject,
                _ => Verdict::Cancel,
            };
            let _ = waiting.answer.send(verdict);
        }
        Ok(())
    }

    /// Cancels `stop` once the host wants the attempt stopped, or once the
    /// disclosure a driver was given lost its authority; otherwise previews
    /// the draft that changed.
    async fn check(&self, at: &Committed<'_>, stop: &CancellationToken, draft: &mut DraftWriter<'_>) -> Result<()> {
        let stopped = self.should_stop(at.req, at.key)?
            || at.disclosed() && at.req.context.coordinator.availability_epoch().await? != at.package.epoch;
        if stopped {
            stop.cancel();
        } else if !stop.is_cancelled() && draft.changed() {
            match self.ledger.snapshot(&at.key.run_id)? {
                Some(snapshot) => {
                    if let Some(preview) = draft.publish(&snapshot, at.package.epoch) {
                        at.req.turn.publish(AgentEvent::HarnessDraft { draft: preview });
                    }
                }
                None => stop.cancel(),
            }
        }
        Ok(())
    }

    /// The phase and report an attempt ends with, from how its driver says
    /// it ended. A driver that wrote its turn ends as it reports; any other
    /// ending keeps the usage the driver reported. An attempt whose driver
    /// was given disclosed text settles, however it ended, only while the
    /// package's epoch is unchanged and its sources are still available;
    /// otherwise it is cancelled.
    async fn settle(&self, at: &Committed<'_>, ended: Ended) -> Result<(AttemptPhase, AttemptReport)> {
        let Ended { outcome, usage } = ended;
        let (phase, report) = match outcome {
            DriverOutcome::Finished { phase, report } => (phase, report),
            DriverOutcome::Answered { text, binding } => self.settle_live_answer(at, &text, binding, usage.clone()).await?,
            DriverOutcome::ResumeRefused { reason } | DriverOutcome::NotStarted { reason } => (AttemptPhase::Failed, AttemptReport { not_started: true, ..AttemptReport::error(reason) }),
            DriverOutcome::Failed { reason } => (AttemptPhase::Failed, AttemptReport { usage: usage.clone(), ..AttemptReport::error(reason) }),
            DriverOutcome::Cancelled => (AttemptPhase::Cancelled, AttemptReport { usage: usage.clone(), ..AttemptReport::error("cancelled by driver") }),
            DriverOutcome::NeedsReconciliation { reason } => (AttemptPhase::NeedsReconciliation, AttemptReport { usage: usage.clone(), ..AttemptReport::error(reason) }),
        };
        let (coordinator, package) = (&at.req.context.coordinator, at.package);
        if at.disclosed() && phase == AttemptPhase::Settled && validate_guard(coordinator, Some(&at.req.run), &package.sources, Some(package.epoch)).is_err() {
            return Ok((AttemptPhase::Cancelled, AttemptReport { usage, ..AttemptReport::error("authorization changed before settlement") }));
        }
        Ok((phase, report))
    }

    /// Settles an answer the driver just gave, bound to its native turn: it
    /// is cancelled at once when the disclosure it was made from changed,
    /// before the host keeps it.
    async fn settle_live_answer(
        &self,
        at: &Committed<'_>,
        text: &str,
        binding: NativeBinding,
        usage: Option<TokenUsage>,
    ) -> Result<(AttemptPhase, AttemptReport)> {
        let req = at.req;
        self.ledger.accepted(at.key, Some(binding))?;
        if req.context.coordinator.availability_epoch().await? != at.package.epoch {
            return Ok((AttemptPhase::Cancelled, AttemptReport { usage, ..AttemptReport::error("disclosure changed before settlement") }));
        }
        at.decision.workspace.as_ref().context("checkout missing")?;
        self.settle_external_completion(at.key, text, usage, false)
    }

    fn settle_external_completion(
        &self,
        key: &AttemptKey,
        text: &str,
        usage: Option<TokenUsage>,
        observed: bool,
    ) -> Result<(AttemptPhase, AttemptReport)> {
        let artifact = self.ledger.artifact(key, "answer", text)?;
        Ok((
            AttemptPhase::Settled,
            AttemptReport { projection: Some(OutcomeProjection::Answer), artifact: Some(artifact), usage, observed, ..Default::default() },
        ))
    }

    /// Observe unresolved attempts at startup and close any turns they
    /// settle. Retry outcomes that startup replay could not project.
    pub(crate) async fn restore(&self, context: &Arc<ContextCoordinator>) -> Result<()> {
        self.context.get_or_init(|| Arc::downgrade(context));
        for record in self.ledger().unresolved()? {
            if let Err(error) = self.observe(&record).await {
                tracing::warn!(attempt_id=%record.key.attempt_id,%error,"could not verify prior execution");
                continue;
            }
            let decided = self.ledger().current(&record.key.run_id)?.is_some_and(|a| {
                a.key == record.key && a.phase.is_terminal() && a.handoff.is_none()
            });
            if decided {
                if let Err(error) = self.project_reconciliation(&record.key).await {
                    tracing::warn!(attempt_id=%record.key.attempt_id,%error,"observed outcome remains pending");
                }
            }
        }
        for attempt in self.ledger().pending_projections()? {
            self.retry_projection(&attempt.key);
        }
        Ok(())
    }

    /// Reinspect an acknowledged original operation without acquiring a new
    /// fence. A missing receipt leaves its original lease in reconciliation.
    pub async fn refresh_observation(&self, key: &AttemptKey) -> Result<AttemptPhase> {
        let record = self.ledger().current(&key.run_id)?.filter(|a| a.key == *key).context("stale_fence")?;
        if record.phase == AttemptPhase::NeedsReconciliation {
            self.observe(&record).await?;
        }
        let current = self.ledger().current(&key.run_id)?.filter(|a| a.key == *key).context("stale_fence")?;
        if current.phase.is_terminal() && current.handoff.is_none() {
            self.project_reconciliation(key).await?;
        }
        Ok(current.phase)
    }

    async fn observe(&self, record: &AttemptRecord) -> Result<()> {
        let driver = record.decision.selected.as_deref().map(|id| self.registry.drivers.for_profile(id));
        let Some(driver) = driver.filter(|d| d.traits().observable) else { return Ok(()) };
        let Some(binding) = record.native.clone() else { return self.unobserved(record) };
        record.scope.workspace.as_ref().context("missing workspace scope")?;
        let observed = driver.observe(record).await;
        let (phase, report) = match observed {
            None | Some(DriverOutcome::NeedsReconciliation { .. }) => return self.unobserved(record),
            Some(DriverOutcome::Finished { phase, report }) => (phase, report),
            Some(DriverOutcome::Answered { text, binding: recovered }) => {
                ensure!(recovered == binding, "recovered result changed native binding");
                self.settle_external_completion(&record.key, &text, None, true)?
            }
            Some(DriverOutcome::Failed { reason } | DriverOutcome::ResumeRefused { reason } | DriverOutcome::NotStarted { reason }) => {
                (AttemptPhase::Failed, AttemptReport::external_error(reason, true, None))
            }
            Some(DriverOutcome::Cancelled) => {
                (AttemptPhase::Cancelled, AttemptReport::external_error("driver confirmed cancellation", true, None))
            }
        };
        if phase == AttemptPhase::Settled {
            let context = self.context.get().and_then(std::sync::Weak::upgrade).context("restored context unavailable")?;
            if validate_guard(&context, None, &record.scope.sources, None).is_err() {
                self.ledger().finish(
                    &record.key,
                    AttemptPhase::Cancelled,
                    AttemptReport { observed: true, ..AttemptReport::error("original source authorization expired") },
                )?;
                return Ok(());
            }
        }
        self.ledger().finish(&record.key, phase, report)?;
        Ok(())
    }

    /// Ends an attempt whose driver can no longer tell what became of it, as
    /// its restart policy has it (§5.8, R11): one that ran in plan changed
    /// nothing and ends `Interrupted`; one that may have written awaits the
    /// owner's reconciliation.
    fn unobserved(&self, record: &AttemptRecord) -> Result<()> {
        match record.scope.restart.effects {
            AttemptEffects::ReadOnly => {
                // The phase it had when the daemon stopped, as recovery noted it.
                let previous_phase = record.report.as_ref().and_then(|r| r.previous_phase).or(Some(record.phase));
                let report = AttemptReport { previous_phase, ..AttemptReport::error("its outcome can no longer be observed; it ran in plan") };
                self.ledger().finish(&record.key, AttemptPhase::Interrupted, report)?;
            }
            AttemptEffects::MayWrite if record.phase != AttemptPhase::NeedsReconciliation => {
                self.ledger().finish(&record.key, AttemptPhase::NeedsReconciliation, AttemptReport::error("original execution can no longer be observed"))?;
            }
            AttemptEffects::MayWrite => {}
        }
        Ok(())
    }

    /// Projects the outcome of the decided attempt `key` and ends its turn
    /// (`project_control`). One that fails goes to the projection retry,
    /// which ends the turn later, whether it failed before the projection's
    /// acknowledgement or at the close after it; the error still reaches the
    /// caller. It runs between the retry's passes. An outcome the retry
    /// holds and projects already (an observation of an attempt whose
    /// projection failed, say) is the retry's: it is tried now, by the
    /// retry, at the stage the retry is at (`leave_to_retry`), so a run
    /// being given up is given up rather than shown here with nothing left
    /// owed.
    pub(super) async fn project_reconciliation(&self, key: &AttemptKey) -> Result<()> {
        let _pass = self.projections.pass().await;
        if self.leave_to_retry(key, tokio::time::Instant::now())? {
            return Ok(());
        }
        let projected = self.project_decided(key).await;
        if projected.is_err() {
            let session = self.ledger().attempt(key).ok().flatten().map(|a| a.session_id);
            self.hold_projection(key, session.as_deref());
        }
        projected
    }

    /// Project the decided outcome and close its turn.
    pub(super) async fn project_decided(&self, key: &AttemptKey) -> Result<()> {
        let context = self.context.get().and_then(std::sync::Weak::upgrade).context("context owner unavailable")?;
        self.ledger().project_control(&RunEngine::new(self.store.clone()), &context, key).await
    }

    fn orders_digest(&self, select: &HarnessSelection) -> Option<String> {
        select.disclose_standing_orders.then(|| blake3::hash(self.standing_orders.as_bytes()).to_hex().to_string())
    }

    /// The builtin loop keeps its own deadline. For external drivers, record
    /// expiry as a stop so a late answer cannot settle the attempt.
    fn should_stop(&self, req: &TurnRequest<'_>, key: &AttemptKey) -> Result<bool> {
        let current = self.ledger.current(&key.run_id)?.context("lost dispatch authority")?;
        let past_deadline = current.scope.deadline_ms.is_some_and(|deadline| chrono::Utc::now().timestamp_millis() >= deadline);
        let outside = !current.scope.restart.in_process;
        let stopped = req.turn.is_aborted() || outside && past_deadline;
        if stopped && matches!(current.phase, AttemptPhase::Running | AttemptPhase::Dispatching) {
            self.ledger.control(
                key,
                &ControlCommand {
                    command_id: format!("stop-{}-{}", key.attempt_id, current.control_revision),
                    control_revision: current.control_revision,
                    action: ControlAction::Cancel,
                },
            )?;
        }
        Ok(stopped
            || current.key != *key
            || !matches!(current.phase, AttemptPhase::Dispatching | AttemptPhase::Running))
    }
}
