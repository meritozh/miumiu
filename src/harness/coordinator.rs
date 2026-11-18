//! Execution ownership stays here while drivers run outside MMDB transactions.
use super::{
    disclosure::Package,
    drivers::*,
    handoff::EffectiveGrant,
    ledger::*,
    routing::{HarnessRouter, Requirements, BUILTIN},
    HarnessSelection, RoutingDecision,
};
use crate::{
    agent::{
        core::{Agent, AgentTurn},
        prompt::PromptRuntime,
        types::AgentEvent,
    },
    features::FeatureSnapshot,
    llm::types::ChatContentPart,
    runtime::{
        context::ContextTurn,
        conversation::ConversationTurnRecord,
        execution::{ExecutionHandle, ExecutionInput},
        run::RunContext,
        store::RuntimeStore,
    },
    work::harness::WorkReview,
};
use anyhow::{ensure, Context, Result};
use mmdb::native_memory::Actor;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
mod builtin;
mod external;
use tokio_util::sync::CancellationToken;

const PREFERENCES: &str = "runtime.harness_preferences_v1";

pub struct AttemptCoordinator {
    pub(super) observers: std::sync::Mutex<std::collections::BTreeSet<String>>,
    pub(super) tasks: tokio_util::task::TaskTracker,
    pub(super) shutdown: CancellationToken,
    pub(super) owner: std::sync::Weak<Self>,
    pub(super) registry: HarnessRouter,
    ledger: AttemptLedger,
    pub(super) drafts: super::draft::LiveDrafts,
    pub(super) store: Arc<RuntimeStore>,
    pub(super) context:
        std::sync::OnceLock<std::sync::Weak<crate::runtime::context::ContextCoordinator>>,
    pub(crate) work: std::sync::OnceLock<std::sync::Weak<crate::work::driver::WorkDriver>>,
    pub(super) work_runtime: std::sync::OnceLock<std::sync::Weak<crate::work::WorkRuntime>>,
    standing_orders: String,
}

pub(crate) struct TurnRequest<'a> {
    pub parent: Option<&'a super::delegate::ChildBinding>,
    pub selection: HarnessSelection,
    pub run: RunContext,
    pub turn: &'a AgentTurn,
    pub agent: &'a Agent,
    pub prompts: &'a PromptRuntime,
    pub features: &'a FeatureSnapshot,
    pub context: Arc<ContextTurn>,
    pub canonical: &'a [ChatContentPart],
    pub model_parts: Vec<ChatContentPart>,
    pub review: Option<&'a WorkReview>,
    pub work: Option<&'a ExecutionInput>,
    pub lease: Option<ExecutionHandle>,
}

impl AttemptCoordinator {
    pub(crate) fn new(
        store: Arc<RuntimeStore>,
        state_root: PathBuf,
        workspace: PathBuf,
        features: &FeatureSnapshot,
        budget: bool,
        orders: String,
        disabled: &[String],
    ) -> Arc<Self> {
        let drivers = super::driver::DriverRegistry::local(disabled);
        Arc::new_cyclic(|owner| Self {
            observers: Default::default(),
            tasks: Default::default(),
            shutdown: CancellationToken::new(),
            owner: owner.clone(),
            registry: HarnessRouter {
                state: store.shared_state(),
                components: Default::default(),
                feature_digest: features.digest.clone(),
                state_root,
                workspace,
                drivers,
                read_feature: features.contains_feature_id(crate::features::WORKSPACE_READ),
                hard_chat_budget: budget,
            },
            drafts: Default::default(),
            ledger: AttemptLedger::new(store.shared_state()),
            store,
            context: Default::default(),
            work: Default::default(),
            work_runtime: Default::default(),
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
        self.registry
            .components
            .get_or_init(|| super::profiles::Components {
                model: router,
                tools,
                features,
                advise,
            });
    }

    fn known(&self, id: &str) -> Result<bool> {
        Ok(id == BUILTIN
            || self.registry.driver(id).is_some()
            || super::profiles::catalog(self.store.state())?
                .0
                .contains_key(id))
    }

    pub fn ledger(&self) -> &AttemptLedger {
        &self.ledger
    }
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
        self.store
            .state()
            .put(PREFERENCES, session, json!(profile))?;
        Ok(())
    }
    pub async fn candidates(&self, selection: &HarnessSelection) -> RoutingDecision {
        self.registry
            .evaluate(
                selection,
                Requirements {
                    work_root: None,
                    is_work: false,
                    needs_work_mutation: false,
                    hard_model_budget: self.registry.hard_chat_budget,
                    external_exclusion: None,
                    recent_success: None,
                },
            )
            .await
    }
    pub async fn control(
        &self,
        key: &AttemptKey,
        command: &ControlCommand,
    ) -> Result<ControlReceipt> {
        let preflight = if let ControlAction::Handoff { profile_id, .. } = &command.action {
            self.preflight_handoff(key, command, profile_id).await?
        } else {
            None
        };
        let receipt = self.ledger.control_preflight(key, command, preflight)?;
        if matches!(
            command.action,
            ControlAction::Reconcile { .. } | ControlAction::Cancel
        ) && receipt.status == ControlStatus::Accepted
            && self
                .ledger
                .current(&key.run_id)?
                .is_some_and(|a| a.phase.is_terminal() && a.handoff.is_none())
        {
            self.project_reconciliation(key).await?;
        }
        Ok(receipt)
    }

    /// The result is an optional canonical external projection. Builtin
    /// execution writes through ContextTurn as events arrive.
    pub(crate) async fn execute(
        &self,
        mut req: TurnRequest<'_>,
    ) -> Result<Option<ConversationTurnRecord>> {
        if req.work.is_none() && req.parent.is_none() && req.selection.preference.is_none() {
            req.selection.preference = self.preference(&req.run.thread_id)?;
        }
        let recent = self.ledger.recent_success(&req.run.thread_id)?;
        let recent_id = recent
            .as_ref()
            .and_then(|r| r.decision["selected"].as_str());
        let mut prior: Option<AttemptRecord> = None;
        let mut refreshes = 0;
        loop {
            ensure!(!req.turn.is_aborted(), "turn cancelled before dispatch");
            if let Some(lease) = &req.lease {
                lease.validate_run(&req.run)?;
            }
            let limits = req.review.map(|w| &w.budget);
            let exclusion = req.review.and_then(|w| w.external_exclusion).or_else(|| {
                req.canonical
                    .iter()
                    .any(|p| !matches!(p, ChatContentPart::Text { .. }))
                    .then_some("unsupported input kind")
            });
            let hard_budget =
                limits.map_or(req.work.is_none() && self.registry.hard_chat_budget, |b| {
                    b.max_tokens.is_some()
                        || b.max_model_calls.is_some()
                        || b.max_active_ms.is_some()
                });
            let inherited = prior
                .as_ref()
                .map(|a| EffectiveGrant::after(self, a))
                .transpose()?;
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
                        work_root: req.review.and_then(|w| w.root.as_deref()),
                        is_work: req.work.is_some(),
                        needs_work_mutation: req.work.is_some_and(|w| w.environment_id.is_some()),
                        hard_model_budget: hard_budget,
                        external_exclusion: exclusion,
                        recent_success: recent_id,
                    },
                )
                .await;
            self.registry
                .advise(
                    &req.run.run_id,
                    &mut decision,
                    req.lease.as_ref(),
                    hard_budget,
                )
                .await?;
            let Some(id) = decision.selected.as_deref() else {
                self.ledger
                    .blocked(&req.run, serde_json::to_value(&decision)?)?;
                anyhow::bail!("harness admission blocked: {}", decision.reason);
            };
            let driver = self.registry.driver(id);
            let mut package = if driver.is_some() {
                if let Some(frame) = req.work {
                    let review = req.review.context("missing Work disclosure scope")?;
                    Package {
                        epoch: req.context.coordinator.availability_epoch().await?,
                        sources: frame.guard_sources(),
                        prompt: review.prompt(frame).await?,
                    }
                } else {
                    Package::chat(
                        &req.context,
                        &req.selection,
                        &self.standing_orders,
                        req.canonical,
                    )
                    .await?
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
                    req.context
                        .add_context_sources(package.sources.clone())
                        .await?;
                    req.model_parts.push(ChatContentPart::text(note));
                }
            }
            let mut resume = None;
            if driver.is_some()
                && prior.is_none()
                && req.selection.disclose_history
                && req.work.is_none()
            {
                if let Some(last) = &recent {
                    let old_scope = &last.scope;
                    if last.decision["selected"] == id
                        && last.decision["profile_rev"] == json!(decision.profile_rev)
                        && old_scope["epoch"] == package.epoch
                        && old_scope["preferences_digest"]
                            == json!(self.orders_digest(&req.selection))
                        && old_scope["disclose_preferences"] == req.selection.disclose_preferences
                    {
                        let previous_sources: Vec<mmdb::context::RecordPin> =
                            serde_json::from_value(old_scope["sources"].clone())?;
                        if previous_sources.iter().all(|p| package.sources.contains(p)) {
                            resume = last
                                .native
                                .clone()
                                .map(serde_json::from_value)
                                .transpose()?;
                        }
                    }
                }
            }
            let selected = decision
                .candidates
                .iter()
                .find(|c| c.profile_id == id)
                .context("missing chosen profile")?;
            let mut grant = match inherited {
                Some(grant) => grant,
                None => EffectiveGrant::initial(
                    &req,
                    &decision,
                    self.work_usage(req.run.work)?,
                    exclusion,
                ),
            };
            if let Some(previous) = &prior {
                EffectiveGrant::check_binding(previous, &decision, selected)?;
                ensure!(
                    previous
                        .handoff
                        .as_ref()
                        .and_then(|h| h.profile_revision.as_deref())
                        == Some(&selected.profile_rev),
                    "handoff target profile revision changed"
                );
            }
            grant.narrow(
                selected,
                driver.is_some(),
                req.selection.delegate.is_some(),
                prior.is_some() && req.work.is_some(),
            )?;
            if let Some(parent) = req.parent {
                parent.check_candidate(selected)?;
            }
            let delegate = super::delegate::validate_grant(self, &req, selected, &decision).await?;
            if let Some(previous) = &prior {
                ensure!(
                    serde_json::to_value(&delegate)? == previous.scope["delegate"],
                    "delegated authority changed during handoff"
                );
            }
            let scope = json!({"run":req.run,"external_driver":driver.is_some(),"checkout_revision":selected.checkout_revision,"host":decision.host,"effective_grant":grant,"read_only":grant.read_only,"approve_writes":grant.approve_writes,
                "delegate":delegate,"parent":req.parent,"sources":package.sources,"epoch":package.epoch,"disclose_history":req.selection.disclose_history,
                "disclose_preferences":req.selection.disclose_preferences,"preferences_digest":self.orders_digest(&req.selection),
                "workspace":decision.workspace,"work":req.run.work,"spec_revision":req.work.map(|w|w.spec_revision),
                "control_revision":req.work.map(|w|w.control_revision),"input_digest":blake3::hash(&serde_json::to_vec(req.canonical)?).to_hex().to_string(),
                "context_digest":blake3::hash(package.prompt.as_bytes()).to_hex().to_string()});
            let attempt = {
                let owner = &req.context.coordinator;
                let store = owner
                    .database
                    .context(owner.access(Some(&req.run), Actor::System))?;
                let _sources =
                    store.validate_current_guard(&package.sources, None, Some(package.epoch))?;
                ensure!(!req.turn.is_aborted(), "turn cancelled before dispatch");
                match self.ledger.dispatch(
                    &req.run,
                    prior.as_ref().map(|p| &p.key),
                    serde_json::to_value(&decision)?,
                    scope,
                ) {
                    Ok(attempt) => attempt,
                    Err(error) => {
                        if error.is::<super::profiles::ProfileChanged>() && refreshes < 2 {
                            refreshes += 1;
                            continue;
                        }
                        if let Some(conflict) = error.downcast_ref::<LeaseConflict>() {
                            decision.reason = conflict.reason.into();
                            decision.selected = None;
                            decision.profile_rev = None;
                            self.ledger
                                .blocked(&req.run, serde_json::to_value(&decision)?)?;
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
                    json!({"error":"cancelled before dispatch","not_started":true}),
                )
            } else {
                self.registry
                    .drivers
                    .get(id)
                    .start(
                        self,
                        super::driver::Dispatch {
                            request: &req,
                            decision: &decision,
                            key,
                            package,
                            resume,
                        },
                    )
                    .await
            };
            let record = match execution {
                Ok(record) => record,
                Err(e) => {
                    // A storage or protocol failure after dispatch cannot be classified as
                    // a failed model call. Prevent another attempt until there is evidence.
                    let current = self
                        .ledger
                        .current(&key.run_id)?
                        .context("attempt missing")?;
                    if !current.phase.is_terminal() {
                        let never_started =
                            driver.is_none() && current.phase == AttemptPhase::Dispatching;
                        let phase = if never_started {
                            AttemptPhase::Failed
                        } else {
                            AttemptPhase::NeedsReconciliation
                        };
                        self.ledger.finish(
                            key,
                            phase,
                            json!({"error":e.to_string(),"not_started":never_started}),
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
                let event: Option<AgentEvent> = record
                    .report
                    .as_ref()
                    .and_then(|r| r.get("terminal"))
                    .filter(|v| !v.is_null())
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?;
                if let Some(event) = event {
                    req.context.emit(event.clone()).await?;
                    req.turn.publish(event);
                }
            }
            if record.phase != AttemptPhase::Settled {
                let detail = record
                    .report
                    .as_ref()
                    .and_then(|r| r["error"].as_str())
                    .unwrap_or("driver stopped");
                anyhow::bail!("harness {:?}: {}", record.phase, detail)
            }
            if driver.is_some() {
                if let (Some(review), Some(work)) = (req.review, req.work) {
                    let proposal = record
                        .report
                        .as_ref()
                        .and_then(|r| r.get("work_proposal"))
                        .context("missing Work proposal")?;
                    review
                        .submit(
                            work,
                            &key.attempt_id,
                            serde_json::from_value(proposal.clone())?,
                        )
                        .await?;
                }
                let turn = self
                    .ledger
                    .project_external(&req.context.coordinator, &req.run, &record)
                    .await?;
                if let Some(artifact) = record.artifacts.iter().find(|a| a.id == "answer") {
                    req.turn.publish(AgentEvent::TextDelta {
                        delta: self.ledger.read_artifact(artifact)?,
                    });
                }
                let usage = record
                    .report
                    .as_ref()
                    .and_then(|r| r.get("usage"))
                    .filter(|v| !v.is_null())
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?;
                req.turn.publish(AgentEvent::Done {
                    stop_reason: crate::llm::types::StopReason::Stop,
                    usage,
                });
                return Ok(Some(turn));
            }
            return Ok(None);
        }
    }

    fn orders_digest(&self, select: &HarnessSelection) -> Option<String> {
        select.disclose_preferences.then(|| {
            blake3::hash(self.standing_orders.as_bytes())
                .to_hex()
                .to_string()
        })
    }

    fn should_stop(&self, req: &TurnRequest<'_>, key: &AttemptKey) -> Result<bool> {
        let current = self
            .ledger
            .current(&key.run_id)?
            .context("lost dispatch authority")?;
        let stopped = req.turn.is_aborted()
            || req
                .parent
                .is_some_and(|p| !self.ledger.child_parent_active(&p.key).unwrap_or(false));
        if stopped
            && matches!(
                current.phase,
                AttemptPhase::Running | AttemptPhase::Dispatching
            )
        {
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
            || !matches!(
                current.phase,
                AttemptPhase::Dispatching | AttemptPhase::Running
            )
            || req.lease.as_ref().and_then(|l| l.stopped()).is_some())
    }
}
