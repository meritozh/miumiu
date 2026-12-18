//! Execution ownership, dispatch, streaming, and recovery live here while
//! drivers run outside MMDB transactions.
use super::{
    disclosure::Package,
    drivers::*,
    ledger::*,
    native::NativeAttempt,
    round::Rounds,
    routing::{HarnessRouter, Requirements, BUILTIN},
    Candidate, HarnessSelection, RoutingDecision,
};
#[cfg(feature = "feature-work")]
use crate::work::harness::WorkReview;
use crate::{
    agent::{
        core::{Agent, AgentTurn},
        prompt::{PromptRequest, PromptRuntime},
        types::{AgentEvent, TokenUsage},
    },
    features::{FeatureSnapshot, KNOWLEDGE_MEMORY},
    llm::types::ChatContentPart,
    runtime::{
        context::{ContextCoordinator, ContextTurn},
        conversation::{ConversationItemContent, ConversationStatus, ConversationTurnRecord},
        execution::{ExecutionHandle, ExecutionInput},
        run::{RunContext, RunEngine},
        store::RuntimeStore,
    },
};
use anyhow::{ensure, Context, Result};
use mmdb::Actor;
use serde_json::json;
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PREFERENCES: &str = "runtime.harness_preferences_v1";

pub struct AttemptCoordinator {
    pub(super) registry: HarnessRouter,
    ledger: AttemptLedger,
    pub(super) drafts: super::draft::LiveDrafts,
    pub(super) store: Arc<RuntimeStore>,
    pub(super) context: std::sync::OnceLock<std::sync::Weak<ContextCoordinator>>,
    #[cfg(feature = "feature-work")]
    pub(super) work_runtime: std::sync::OnceLock<std::sync::Weak<crate::work::WorkRuntime>>,
    #[cfg(feature = "feature-work")]
    pub(crate) work_intake: std::sync::OnceLock<std::sync::Weak<crate::work::intake::WorkIntake>>,
    standing_orders: String,
}

pub(crate) struct TurnRequest<'a> {
    pub selection: HarnessSelection,
    pub chat_workspace_root: Option<PathBuf>,
    pub run: RunContext,
    pub turn: &'a AgentTurn,
    pub agent: &'a Agent,
    pub prompts: &'a PromptRuntime,
    pub features: &'a FeatureSnapshot,
    pub context: Arc<ContextTurn>,
    pub canonical: &'a [ChatContentPart],
    pub model_parts: Vec<ChatContentPart>,
    #[cfg(feature = "feature-work")]
    pub review: Option<&'a WorkReview>,
    pub work: Option<&'a ExecutionInput>,
    pub lease: Option<ExecutionHandle>,
}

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
        state_root: PathBuf,
        workspace: PathBuf,
        features: &FeatureSnapshot,
        budget: bool,
        orders: String,
        disabled: &[String],
    ) -> Arc<Self> {
        let external_drivers = [("codex", ExternalDriver::Codex), ("claude-code", ExternalDriver::ClaudeCode)]
            .into_iter()
            .filter(|(id, _)| !disabled.iter().any(|d| d == id))
            .collect::<BTreeMap<_, _>>();
        Arc::new(Self {
            registry: HarnessRouter {
                state: store.shared_state(),
                components: Default::default(),
                feature_digest: features.digest.clone(),
                state_root,
                workspace,
                external_drivers,
                read_feature: features.contains_feature_id(crate::features::WORKSPACE_READ),
                hard_chat_budget: budget,
            },
            drafts: Default::default(),
            ledger,
            store,
            context: Default::default(),
            #[cfg(feature = "feature-work")]
            work_runtime: Default::default(),
            #[cfg(feature = "feature-work")]
            work_intake: Default::default(),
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
        Ok(id == BUILTIN
            || self.registry.driver(id).is_some()
            || super::routing::catalog(self.store.state())?.0.contains_key(id))
    }

    pub fn ledger(&self) -> &AttemptLedger { &self.ledger }

    pub fn preference(&self, session: &str) -> Result<Option<String>> {
        self.store.assert_chat_session(session)?;
        self.store
            .state()
            .get(PREFERENCES, session)?
            .map(|entry| serde_json::from_value(entry.value))
            .transpose()
            .map(Option::flatten)
            .map_err(Into::into)
    }

    pub fn set_preference(&self, session: &str, profile: Option<&str>) -> Result<()> {
        self.store.assert_chat_session(session)?;
        if let Some(id) = profile {
            ensure!(self.known(id)?, "unknown harness profile");
        }
        self.store.state().put(PREFERENCES, session, json!(profile))?;
        Ok(())
    }

    pub async fn candidates(&self, selection: &HarnessSelection) -> RoutingDecision {
        self.registry
            .evaluate(
                selection,
                Requirements {
                    work_root: None,
                    chat_workspace_root: None,
                    is_work: false,
                    needs_work_mutation: false,
                    hard_model_budget: self.registry.hard_chat_budget,
                    external_exclusion: None,
                    recent_success: None,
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
        work_transfer: bool,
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
        scope.narrow(selected, self.registry.driver(&selected.profile_id).is_some(), work_transfer)?;
        Ok(selected)
    }

    /// The result is an optional canonical external projection. Builtin
    /// execution writes through ContextTurn as events arrive.
    pub(crate) async fn execute(&self, mut req: TurnRequest<'_>) -> Result<Option<ConversationTurnRecord>> {
        if req.work.is_none() && req.selection.preference.is_none() {
            req.selection.preference = self.preference(&req.run.session_id)?;
        }
        let recent = self.ledger.recent_success(&req.run.session_id)?;
        let recent_id = recent.as_ref().and_then(|r| r.decision.selected.as_deref());
        let mut prior: Option<AttemptRecord> = None;
        let mut refreshes = 0;
        loop {
            ensure!(!req.turn.is_aborted(), "turn cancelled before dispatch");
            if let Some(lease) = &req.lease {
                lease.validate_run(&req.run)?;
            }
            #[cfg(feature = "feature-work")]
            let (limits, review_exclusion, work_root) = (
                req.review.map(|w| &w.budget),
                req.review.and_then(|w| w.external_exclusion),
                req.review.and_then(|w| w.root.as_deref()),
            );
            #[cfg(not(feature = "feature-work"))]
            let (limits, review_exclusion, work_root): (Option<&crate::work::WorkBudget>, Option<&'static str>, Option<&Path>) =
                (None, None, None);
            let exclusion = review_exclusion.or_else(|| {
                req.canonical
                    .iter()
                    .any(|p| !matches!(p, ChatContentPart::Text { .. }))
                    .then_some("unsupported input kind")
            });
            let hard_budget = limits.map_or(req.work.is_none() && self.registry.hard_chat_budget, |b| {
                b.max_tokens.is_some() || b.max_model_calls.is_some() || b.max_active_ms.is_some()
            });
            let inherited = prior.as_ref().map(|a| AttemptScope::after(self, a)).transpose()?;
            if let Some(grant) = &inherited {
                req.selection.read_only |= grant.read_only;
                req.selection.approve_writes |= grant.approve_writes;
            }
            let agent_budget = req.agent.run_budget();
            let hard_budget = hard_budget
                || inherited.as_ref().is_some_and(|g| g.hard())
                || agent_budget.max_total_tokens.is_some()
                || agent_budget.max_model_iterations.is_some()
                || agent_budget.max_duration.is_some();
            let mut decision = self
                .registry
                .evaluate(
                    &req.selection,
                    Requirements {
                        work_root,
                        chat_workspace_root: req.chat_workspace_root.as_deref(),
                        is_work: req.work.is_some(),
                        needs_work_mutation: req.work.is_some_and(|w| w.environment_id.is_some()),
                        hard_model_budget: hard_budget,
                        external_exclusion: exclusion,
                        recent_success: recent_id,
                    },
                )
                .await;
            self.registry.advise(&req.run.run_id, &mut decision, req.lease.as_ref(), hard_budget).await?;
            let Some(id) = decision.selected.as_deref() else {
                self.ledger.blocked(&req.run, decision.clone())?;
                anyhow::bail!("harness admission blocked: {}", decision.reason);
            };
            let driver = self.registry.driver(id);
            let mut package = if driver.is_some() {
                if let Some(_frame) = req.work {
                    #[cfg(feature = "feature-work")]
                    {
                        let review = req.review.context("missing Work disclosure scope")?;
                        Package {
                            epoch: req.context.coordinator.availability_epoch().await?,
                            sources: _frame.guard_sources(),
                            prompt: review.prompt(_frame).await?,
                        }
                    }
                    #[cfg(not(feature = "feature-work"))]
                    anyhow::bail!("missing Work disclosure scope")
                } else {
                    Package::chat(&req.context, &req.selection, &self.standing_orders, req.canonical).await?
                }
            } else {
                Package {
                    epoch: req.context.coordinator.availability_epoch().await?,
                    sources: vec![req.context.user.pin.clone()],
                    prompt: String::new(),
                }
            };
            if let Some(previous) = &prior {
                let note = package.transfer(&self.ledger, previous, &decision, driver.is_some())?;
                if driver.is_some() {
                    package.prompt.push_str(&note);
                } else {
                    req.context.add_context_sources(package.sources.clone()).await?;
                    req.model_parts.push(ChatContentPart::text(note));
                }
            }
            let mut resume = None;
            if driver.is_some() && prior.is_none() && req.selection.disclose_history && req.work.is_none() {
                if let Some(last) = &recent {
                    if last.decision.selected.as_deref() == Some(id)
                        && last.decision.profile_rev == decision.profile_rev
                        && last.scope.epoch == package.epoch
                        && last.scope.standing_orders_digest == self.orders_digest(&req.selection)
                        && last.scope.disclose_standing_orders == req.selection.disclose_standing_orders
                        && last.scope.sources.iter().all(|p| package.sources.contains(p))
                    {
                        resume = last.native.clone();
                    }
                }
            }
            let mut scope = match inherited {
                Some(scope) => scope,
                None => AttemptScope::initial_grant(&req, &decision, self.work_usage(req.run.work)?, exclusion),
            };
            let selected = self.admit_candidate(
                &decision,
                prior.as_ref(),
                &mut scope,
                None,
                prior.is_some() && req.work.is_some(),
                true,
            )?;
            scope.bind_attempt(&req, selected, &decision, &package, driver.is_some(), self.orders_digest(&req.selection))?;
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
            } else if let Some(external) = driver {
                Box::pin(self.external(&req, external, &decision, key, package, resume)).await
            } else {
                Box::pin(self.native(&req, &decision, key)).await
            };
            let record = match execution {
                Ok(record) => record,
                Err(e) => {
                    let current = self.ledger.current(&key.run_id)?.context("attempt missing")?;
                    if !current.phase.is_terminal() {
                        let never_started = driver.is_none() && current.phase == AttemptPhase::Dispatching;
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
            if driver.is_none() && record.phase.is_terminal() {
                if let Some(event) = record.report.as_ref().and_then(|r| r.terminal.clone()) {
                    req.context.emit(event.clone()).await?;
                    req.turn.publish(event);
                }
            }
            if record.phase != AttemptPhase::Settled {
                let detail = record.report.as_ref().and_then(|r| r.error.as_deref()).unwrap_or("driver stopped");
                anyhow::bail!("harness {:?}: {}", record.phase, detail)
            }
            if driver.is_some() {
                #[cfg(feature = "feature-work")]
                if let (Some(review), Some(work)) = (req.review, req.work) {
                    let proposal = record.report.as_ref().and_then(|r| r.work_proposal.clone()).context("missing Work proposal")?;
                    review.submit(work, &key.attempt_id, proposal).await?;
                }
                let turn = self.ledger.project_external(&req.context.coordinator, &req.run, &record).await?;
                if let Some(artifact) = record.artifacts.iter().find(|a| a.id == "answer") {
                    req.turn.publish(AgentEvent::TextDelta { delta: self.ledger.read_artifact(artifact)? });
                }
                let usage = record.report.as_ref().and_then(|r| r.usage.clone());
                req.turn.publish(AgentEvent::Done { stop_reason: crate::llm::types::StopReason::Stop, usage });
                return Ok(Some(turn));
            }
            return Ok(None);
        }
    }

    async fn native(&self, req: &TurnRequest<'_>, decision: &RoutingDecision, key: &AttemptKey) -> Result<AttemptRecord> {
        let selected = decision
            .candidates
            .iter()
            .find(|c| Some(&c.profile_id) == decision.selected.as_ref())
            .context("missing selected candidate")?;
        let grant = self.ledger.attempt(key)?.context("missing attempt")?.scope;
        let (read_only, approve_writes) = (grant.read_only, grant.approve_writes);
        let tools = if let (Some(path), Some(revision)) = (decision.workspace.as_deref(), selected.checkout_revision.as_deref()) {
            #[cfg(feature = "feature-work")]
            if let Some(input) = req.work {
                let review = req.review.context("missing scoped Work reviewer")?;
                let snapshot = req.agent.bounded_tools(Some(path), true)?;
                Some(review.pinned_tools(snapshot, input, path, revision).await?)
            } else {
                Some(req.agent.pinned_review_tools(path, revision).await?)
            }
            #[cfg(not(feature = "feature-work"))]
            {
                let _ = req.work;
                Some(req.agent.pinned_review_tools(path, revision).await?)
            }
        } else if read_only || approve_writes {
            Some(req.agent.bounded_tools(decision.workspace.as_deref(), read_only)?)
        } else if req.work.is_none() {
            match req.chat_workspace_root.as_deref() {
                Some(workspace) => Some(
                    req.agent
                        .workspace_tools_snapshot(workspace, req.context.user_turn())?,
                ),
                None => None,
            }
        } else {
            None
        };
        let native = NativeAttempt {
            grant: grant.clone(),
            key: key.clone(),
            ledger: self.ledger.clone(),
            tools,
            approve_writes,
            profile: selected.profile.clone(),
        };
        let local = req.turn.attempt_turn();
        let previous_items = req.context.projected_turn().await.0.items.len();
        let mut prefixes = Vec::new();
        if req.work.is_none() {
            let prompt = req.prompts.render(
                req.features,
                &PromptRequest {
                    session_id: req.run.session_id.clone(),
                    topic_id: req.run.topic_id,
                },
            );
            if let Some(focus_topic_id) = req.run.topic_id {
                #[cfg(feature = "feature-work")]
                let presented_works = self
                    .work_intake
                    .get()
                    .and_then(|w| w.upgrade())
                    .map(|intake| intake.presented_work_tags(&req.run.session_id))
                    .unwrap_or_default();
                #[cfg(not(feature = "feature-work"))]
                let presented_works = std::collections::HashMap::new();
                if let Some(board) = req.context.coordinator.render_ephemeral_topics_board(
                    &req.run.session_id,
                    focus_topic_id,
                    &presented_works,
                ) {
                    prefixes.push(ChatContentPart::text(board));
                }
            }
            prefixes.extend(prompt.ephemeral.into_iter().map(ChatContentPart::text));
            // The answer depends on the message it answers; recalled memories are no source.
            req.context.add_context_sources(vec![req.context.user.pin.clone()]).await?;
            if req.features.contains_feature_id(KNOWLEDGE_MEMORY) {
                // Personal memories go only where this turn's model may take
                // session content: a profile can pin one on another provider.
                let pinned = selected.profile.as_ref().and_then(|p| p.model.as_ref());
                let personal = self
                    .registry
                    .components
                    .get()
                    .is_some_and(|c| c.model.agent_route_trusted(false, pinned));
                let query = crate::llm::types::content_parts_text(req.canonical);
                if let Some(memories) = req.context.coordinator.memory_prefix(&query, personal).await? {
                    prefixes.push(ChatContentPart::text(memories));
                }
            }
        }
        let model_parts = req
            .context
            .coordinator
            .frozen_model_parts(req.canonical, &req.context.user_parts, req.model_parts.clone())
            .await?;
        if self.should_stop(req, key)? {
            return self.ledger.finish(
                key,
                AttemptPhase::Cancelled,
                AttemptReport { not_started: true, ..AttemptReport::error("cancelled before native model") },
            );
        }
        self.ledger.accepted(key, None)?;
        *req.context.attempt.write().unwrap_or_else(|e| e.into_inner()) = Some(native);
        let mut task = Box::pin(req.agent.prompt_turn(crate::agent::core::TurnInput {
            canonical_parts: req.context.user_parts.clone(),
            model_parts: Some(model_parts),
            ephemeral_prefixes: prefixes,
            run_context: Some(req.run.clone()),
            context: Some(req.context.clone()),
            turn: Some(&local),
        }));
        let mut watch_error = None;
        let mut clock = tokio::time::interval(Duration::from_millis(100));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let result = loop {
            tokio::select! {
                out = &mut task => break out,
                _ = watch_tick(&self.ledger, &mut clock) => match self.should_stop(req, key) {
                    Ok(true) => local.abort(),
                    Err(error) => { local.abort(); watch_error = Some(error); }
                    Ok(false) => {}
                }
            }
        };
        *req.context.attempt.write().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(error) = watch_error {
            return Err(error);
        }
        // A builtin attempt always ends in its real phase. Usage that could not be
        // confirmed stays unknown in the attempt's meter; a successor under a hard budget
        // refuses to dispatch on unknown prior spend (`remaining_budget`), and Work keeps
        // its own uncertainty in WorkUsage.
        let (phase, error) = match result {
            Ok(()) => (AttemptPhase::Settled, None),
            Err(e) if local.is_aborted() => (AttemptPhase::Cancelled, Some(format!("cancelled: {e}"))),
            Err(e) => (AttemptPhase::Failed, Some(e.to_string())),
        };
        let mut report = AttemptReport { projection: Some("builtin".into()), error, ..Default::default() };
        if phase == AttemptPhase::Settled {
            let (turn, _) = req.context.projected_turn().await;
            if let Some(text) = turn
                .items
                .iter()
                .skip(previous_items)
                .rev()
                .filter(|i| i.status == ConversationStatus::Completed)
                .find_map(|i| match &i.content {
                    ConversationItemContent::AssistantMessage { text } if !text.is_empty() => Some(text),
                    _ => None,
                })
            {
                report.artifact = Some(self.ledger.artifact(key, "answer", text)?);
            }
        }
        report.terminal = local.take_terminal();
        report.usage = report.terminal.as_ref().and_then(|ev| match ev {
            AgentEvent::Done { usage, .. } => usage.clone(),
            _ => None,
        });
        report.sources = Some(req.context.context_sources().await);
        self.ledger.finish(key, phase, report)
    }

    async fn external(
        &self,
        req: &TurnRequest<'_>,
        driver: ExternalDriver,
        decision: &RoutingDecision,
        key: &AttemptKey,
        pkg: Package,
        resume: Option<NativeBinding>,
    ) -> Result<AttemptRecord> {
        let root = decision.workspace.as_ref().context("checkout missing")?;
        let rev = decision.profile_rev.as_ref().context("profile revision missing")?;
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(32);
        let start = ExternalStart {
            attempt_id: key.attempt_id.clone(),
            run_id: key.run_id.clone(),
            fence: key.fence,
            profile_rev: rev.clone(),
            workspace: root.clone(),
            prompt: pkg.prompt,
            resume,
        };
        let task = driver.run(&self.registry.state_root, start, cancel.clone(), tx);
        tokio::pin!(task);
        let mut draft = self.drafts.open(key);
        let (mut usage, mut outcome, mut events_open, mut ingress_error) = (None, None, true, None);
        let mut check_interval = tokio::time::interval(Duration::from_millis(100));
        check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while outcome.is_none() || events_open {
            tokio::select! {
                event = rx.recv(), if events_open => match event {
                    Some(ExternalEvent::Accepted { binding }) => {
                        if let Err(error) = self.ledger.accepted(key, Some(binding)) { cancel.cancel(); ingress_error = Some(error); }
                    }
                    Some(ExternalEvent::Evidence { path, commit, blob, offset, text, ack }) => {
                        let saved = (|| -> Result<()> {
                            ensure!(
                                decision.candidates.iter().find(|c| Some(&c.profile_id) == decision.selected.as_ref()).and_then(|c| c.checkout_revision.as_ref()) == Some(&commit),
                                "evidence outside frozen checkout"
                            );
                            ensure!(!self.should_stop(req, key)?, "evidence release stopped");
                            validate_guard(&req.context.coordinator, Some(&req.run), &pkg.sources, Some(pkg.epoch))?;
                            let name = format!("git-{}", blake3::hash(&serde_json::to_vec(&(&path, &blob, offset))?).to_hex());
                            let content = serde_json::to_string(&json!({"path": path, "commit": commit, "blob": blob, "offset": offset, "text": text}))?;
                            self.ledger.artifact(key, &name, &content)?;
                            Ok(())
                        })();
                        let _ = ack.send(saved.as_ref().map(|_| ()).map_err(|e| e.to_string()));
                        if let Err(error) = saved { cancel.cancel(); ingress_error = Some(error); }
                    }
                    Some(ExternalEvent::Progress { text }) if !cancel.is_cancelled() => draft.append(&text),
                    Some(ExternalEvent::Progress { .. }) => {}
                    Some(ExternalEvent::Usage { input_tokens, output_tokens }) => {
                        usage = Some(TokenUsage { input_tokens, output_tokens, total_tokens: input_tokens.saturating_add(output_tokens), ..Default::default() });
                    }
                    None => events_open = false,
                },
                result = &mut task, if outcome.is_none() => outcome = Some(result),
                _ = watch_tick(&self.ledger, &mut check_interval), if outcome.is_none() => {
                    let stop = (|| -> Result<bool> {
                        Ok(self.should_stop(req, key)?)
                    })();
                    let changed = match stop {
                        Ok(true) => Ok(true),
                        Ok(false) => req.context.coordinator.availability_epoch().await.map(|e| e != pkg.epoch),
                        Err(e) => Err(e),
                    };
                    match changed {
                        Ok(false) if !cancel.is_cancelled() && draft.changed() => match self.ledger.snapshot(&key.run_id) {
                            Ok(Some(snapshot)) => if let Some(preview) = draft.publish(&snapshot, pkg.epoch) {
                                req.turn.publish(AgentEvent::HarnessDraft { draft: preview });
                            },
                            Ok(None) => cancel.cancel(),
                            Err(e) => { cancel.cancel(); ingress_error = Some(e); }
                        },
                        Ok(false) => {}
                        Ok(true) => cancel.cancel(),
                        Err(e) => { cancel.cancel(); ingress_error = Some(e); }
                    }
                }
            }
        }
        if let Some(error) = ingress_error {
            return Err(error);
        }
        let (phase, report) = match outcome.context("driver outcome missing")? {
            ExternalOutcome::Completed { text, binding } => {
                self.ledger.accepted(key, Some(binding))?;
                if req.context.coordinator.availability_epoch().await? != pkg.epoch {
                    return self.ledger.finish(
                        key,
                        AttemptPhase::Cancelled,
                        AttemptReport { usage, ..AttemptReport::error("disclosure changed before settlement") },
                    );
                }
                let expected_commit = decision
                    .candidates
                    .iter()
                    .find(|c| Some(&c.profile_id) == decision.selected.as_ref())
                    .and_then(|c| c.checkout_revision.as_deref());
                let (phase, report) = self
                    .settle_external_completion(
                        key,
                        root,
                        &text,
                        usage.clone(),
                        false,
                        #[cfg(feature = "feature-work")]
                        req.review,
                        #[cfg(feature = "feature-work")]
                        req.work,
                        #[cfg(feature = "feature-work")]
                        Some(expected_commit),
                        #[cfg(not(feature = "feature-work"))]
                        req.work.is_some(),
                    )
                    .await?;
                if phase != AttemptPhase::Settled {
                    return self.ledger.finish(key, phase, report);
                }
                (phase, report)
            }
            ExternalOutcome::NotStarted { reason } => (AttemptPhase::Failed, AttemptReport { not_started: true, ..AttemptReport::error(reason) }),
            ExternalOutcome::Failed { reason } => (AttemptPhase::Failed, AttemptReport { usage: usage.clone(), ..AttemptReport::error(reason) }),
            ExternalOutcome::Cancelled => (AttemptPhase::Cancelled, AttemptReport { usage: usage.clone(), ..AttemptReport::error("cancelled by driver") }),
            ExternalOutcome::NeedsReconciliation { reason } => (AttemptPhase::NeedsReconciliation, AttemptReport { usage: usage.clone(), ..AttemptReport::error(reason) }),
        };
        if phase == AttemptPhase::Settled && validate_guard(&req.context.coordinator, Some(&req.run), &pkg.sources, Some(pkg.epoch)).is_err() {
            return self.ledger.finish(key, AttemptPhase::Cancelled, AttemptReport { usage, ..AttemptReport::error("authorization changed before settlement") });
        }
        self.ledger.finish(key, phase, report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn settle_external_completion(
        &self,
        key: &AttemptKey,
        workspace: &Path,
        text: &str,
        usage: Option<TokenUsage>,
        observed: bool,
        #[cfg(feature = "feature-work")] review: Option<&WorkReview>,
        #[cfg(feature = "feature-work")] work_input: Option<&ExecutionInput>,
        #[cfg(feature = "feature-work")] expected_commit: Option<Option<&str>>,
        #[cfg(not(feature = "feature-work"))] has_work: bool,
    ) -> Result<(AttemptPhase, AttemptReport)> {
        let artifact = self.ledger.artifact(key, "answer", text)?;
        #[cfg(feature = "feature-work")]
        let work_proposal = {
            let prepared: Result<Option<crate::work::ReportDraft>> = async {
                let Some((review, input)) = review.zip(work_input) else { return Ok(None) };
                let checkout = crate::tools::pinned_checkout::Checkout::open(workspace).await?;
                if let Some(expected) = expected_commit {
                    ensure!(expected == Some(checkout.commit.as_str()), "checkout changed since dispatch");
                }
                Ok(Some(review.prepare_report(input, &key.attempt_id, text, &checkout).await?))
            }
            .await;
            if observed {
                prepared?
            } else {
                match prepared {
                    Ok(draft) => draft,
                    Err(err) => return Ok((
                        AttemptPhase::Failed,
                        AttemptReport { artifact: Some(artifact), ..AttemptReport::external_error(format!("invalid work report: {err}"), false, usage) },
                    )),
                }
            }
        };
        #[cfg(not(feature = "feature-work"))]
        let work_proposal: Option<crate::work::ReportDraft> = if has_work {
            if observed {
                anyhow::bail!("Work scope unavailable");
            }
            return Ok((
                AttemptPhase::Failed,
                AttemptReport { artifact: Some(artifact), ..AttemptReport::external_error("invalid work report: work feature unavailable", false, usage) },
            ));
        } else {
            None
        };
        Ok((
            AttemptPhase::Settled,
            AttemptReport { projection: Some("external".into()), artifact: Some(artifact), work_proposal, usage, observed, ..Default::default() },
        ))
    }

    pub(crate) async fn restore(
        &self,
        context: &Arc<ContextCoordinator>,
        runs: &RunEngine,
        #[cfg(feature = "feature-work")] work: Option<&Arc<crate::work::WorkRuntime>>,
    ) -> Result<()> {
        self.context.get_or_init(|| Arc::downgrade(context));
        #[cfg(feature = "feature-work")]
        if let Some(work) = work {
            self.work_runtime.get_or_init(|| Arc::downgrade(work));
        }
        #[cfg(feature = "feature-work")]
        let work_present = work.is_some();
        #[cfg(not(feature = "feature-work"))]
        let work_present = false;
        for record in self.ledger().unresolved()? {
            if record.work.is_some() != work_present {
                continue;
            }
            #[cfg(feature = "feature-work")]
            let res = self.observe(&record, work, runs).await;
            #[cfg(not(feature = "feature-work"))]
            let res = self.observe(&record, runs).await;
            if let Err(error) = res {
                tracing::warn!(attempt_id=%record.key.attempt_id,%error,"could not verify prior execution")
            }
        }
        self.ledger().replay_projections(runs, context).await
    }

    /// Reinspect an acknowledged original operation without acquiring a new
    /// fence. A missing receipt leaves its original lease in reconciliation.
    pub async fn refresh_observation(&self, key: &AttemptKey) -> Result<AttemptPhase> {
        let record = self.ledger().current(&key.run_id)?.filter(|a| a.key == *key).context("stale_fence")?;
        if record.phase == AttemptPhase::NeedsReconciliation {
            #[cfg(feature = "feature-work")]
            {
                let runtime = self.work_runtime.get().and_then(std::sync::Weak::upgrade);
                ensure!(record.work.is_none() || runtime.is_some(), "Work scope unavailable");
                self.observe(&record, runtime.as_ref(), &RunEngine::new(self.store.clone())).await?;
            }
            #[cfg(not(feature = "feature-work"))]
            {
                ensure!(record.work.is_none(), "Work scope unavailable");
                self.observe(&record, &RunEngine::new(self.store.clone())).await?;
            }
        }
        let current = self.ledger().current(&key.run_id)?.filter(|a| a.key == *key).context("stale_fence")?;
        if current.phase.is_terminal() && current.handoff.is_none() {
            self.project_reconciliation(key).await?;
        }
        Ok(current.phase)
    }

    async fn observe(
        &self,
        record: &AttemptRecord,
        #[cfg(feature = "feature-work")] work: Option<&Arc<crate::work::WorkRuntime>>,
        #[cfg_attr(not(feature = "feature-work"), allow(unused_variables))] runs: &RunEngine,
    ) -> Result<()> {
        let Some(driver) = record.decision.selected.as_deref().and_then(|id| self.registry.driver(id)) else { return Ok(()) };
        let Some(binding) = record.native.clone() else { return Ok(()) };
        let workspace = record.scope.workspace.clone().context("missing workspace scope")?;
        let observed = driver.observe(&self.registry.state_root, &workspace, &binding).await;
        let (phase, report) = match observed {
            None => {
                if record.phase != AttemptPhase::NeedsReconciliation {
                    self.ledger().finish(&record.key, AttemptPhase::NeedsReconciliation, AttemptReport::error("original execution can no longer be observed"))?;
                }
                return Ok(());
            }
            Some(ExternalOutcome::Completed { text, binding: recovered }) => {
                ensure!(recovered == binding, "recovered result changed native binding");
                #[cfg(feature = "feature-work")]
                let (frame, review) = if let (Some(runtime), Some(owner)) = (work, record.work) {
                    let frame = runs.reserved_input(&record.key.run_id)?;
                    let spec = runtime.store.spec(owner.work_id, frame.spec_revision)?;
                    let review = WorkReview::new(runtime.clone(), &spec.definition, None);
                    ensure!(review.root.as_ref() == Some(&workspace) && review.external_exclusion.is_none(), "Work grant no longer covers original checkout");
                    (Some(frame), Some(review))
                } else {
                    (None, None)
                };
                self.settle_external_completion(
                    &record.key,
                    &workspace,
                    &text,
                    None,
                    true,
                    #[cfg(feature = "feature-work")]
                    review.as_ref(),
                    #[cfg(feature = "feature-work")]
                    frame.as_ref(),
                    #[cfg(feature = "feature-work")]
                    None,
                    #[cfg(not(feature = "feature-work"))]
                    record.work.is_some(),
                )
                .await?
            }
            Some(ExternalOutcome::Failed { reason } | ExternalOutcome::NotStarted { reason }) => {
                (AttemptPhase::Failed, AttemptReport::external_error(reason, true, None))
            }
            Some(ExternalOutcome::Cancelled) => {
                (AttemptPhase::Cancelled, AttemptReport::external_error("driver confirmed cancellation", true, None))
            }
            Some(ExternalOutcome::NeedsReconciliation { .. }) => return Ok(()),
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

    pub(super) async fn project_reconciliation(&self, key: &AttemptKey) -> Result<()> {
        let context = self.context.get().and_then(std::sync::Weak::upgrade).context("context owner unavailable")?;
        let rounds = self.rounds();
        self.ledger().project_control(&RunEngine::new(self.store.clone()), &context, rounds.as_deref(), key).await
    }

    /// The owner of the rounds attempts run for, once `restore` bound it.
    /// Until `RoundOwner` replaces the Work-specific rebuild in `observe`,
    /// the binding is Work's runtime itself.
    pub(super) fn rounds(&self) -> Option<Arc<dyn Rounds>> {
        #[cfg(feature = "feature-work")]
        return self.work_runtime.get().and_then(std::sync::Weak::upgrade).map(|work| work as Arc<dyn Rounds>);
        #[cfg(not(feature = "feature-work"))]
        None
    }

    fn orders_digest(&self, select: &HarnessSelection) -> Option<String> {
        select.disclose_standing_orders.then(|| blake3::hash(self.standing_orders.as_bytes()).to_hex().to_string())
    }

    fn should_stop(&self, req: &TurnRequest<'_>, key: &AttemptKey) -> Result<bool> {
        let current = self.ledger.current(&key.run_id)?.context("lost dispatch authority")?;
        let stopped = req.turn.is_aborted();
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
            || !matches!(current.phase, AttemptPhase::Dispatching | AttemptPhase::Running)
            || req.lease.as_ref().and_then(|l| l.stopped()).is_some())
    }
}
