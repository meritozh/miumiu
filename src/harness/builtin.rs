//! The builtin harness: the daemon's own agent loop runs the attempt in the
//! session's window, through the host's tool gates (`NativeAttempt`). Every
//! custom profile configures it.
use super::{
    driver::{DriverInput, DriverInputKind, DriverModes, DriverOutcome, DriverTraits, DriverTurn, HarnessDriver, Probe, ProbeTarget, WorkspaceNeed},
    ledger::{AttemptLedger, AttemptPhase, AttemptRecord, AttemptReport, OutcomeProjection},
    native::NativeAttempt,
    permission::Consent,
    routing::BUILTIN,
    ModelBinding,
};
use crate::{
    agent::types::AgentEvent,
    features::FeatureSnapshot,
    llm::{
        router::LlmRouter,
        types::{ChatContentPart, ProviderId, TaskType},
    },
    runtime::conversation::{ConversationItemContent, ConversationStatus},
};
use anyhow::{bail, ensure, Context, Result};
use miumiu_contracts::permission::{InteractionMode, RuntimeMode, RuntimeModes};
use serde_json::json;
use std::sync::Arc;

/// In the daemon, metered, in the session's window. It has no reviewer of its
/// own to decide for the owner, so it runs no `auto`.
pub(super) const TRAITS: DriverTraits = DriverTraits {
    in_process: true,
    observable: false,
    meters_model_calls: true,
    input: DriverInputKind::SessionWindow,
    workspace: WorkspaceNeed::Optional,
    resumes_native_thread: false,
    modes: DriverModes::Runtime(RuntimeModes::of(&[
        RuntimeMode::ApprovalRequired,
        RuntimeMode::AutoAcceptEdits,
        RuntimeMode::FullAccess,
    ])),
    needs_shell: false,
};

/// The profile revision a candidate records before any probe admitted it.
pub(super) fn unprobed_revision(plan: bool) -> &'static str {
    if plan {
        "builtin-read-v1"
    } else {
        "builtin-v1"
    }
}

/// The model a builtin attempt calls: the one its profile pins, or else the
/// route for its kind of turn. Refuses one whose adapter or credentials are
/// missing.
pub(super) fn resolve_model(models: &LlmRouter, pinned: Option<&ModelBinding>, work: bool) -> Result<ModelBinding> {
    let registry = models.registry();
    let route = if let Some(binding) = pinned {
        let id = ProviderId::from_route_name(&binding.provider).context("unknown profile provider")?;
        registry.resolve_provider_model(id, &binding.model)?
    } else {
        registry.resolve_route(if work { TaskType::General } else { TaskType::Chat })?
    };
    ensure!(
        models.has_provider(route.provider.id) && route.provider.is_authenticated(),
        "model adapter or credentials unavailable"
    );
    Ok(ModelBinding {
        provider: route.route.provider,
        model: route.route.model,
    })
}

pub(crate) struct BuiltinDriver {
    ledger: AttemptLedger,
    models: Arc<LlmRouter>,
    feature_digest: String,
}

impl BuiltinDriver {
    /// Runs attempts of `ledger` on `models`, under the daemon's `features`.
    pub(crate) fn new(ledger: AttemptLedger, models: Arc<LlmRouter>, features: &FeatureSnapshot) -> Self {
        Self {
            ledger,
            models,
            feature_digest: features.digest.clone(),
        }
    }
}

#[async_trait::async_trait]
impl HarnessDriver for BuiltinDriver {
    fn id(&self) -> &str {
        BUILTIN
    }

    fn traits(&self) -> &DriverTraits {
        &TRAITS
    }

    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        let plan = target.mode.interaction == InteractionMode::Plan;
        let pinned = target.profile.and_then(|p| p.model.as_ref());
        let model = match resolve_model(&self.models, pinned, target.is_work) {
            Ok(model) => model,
            Err(error) => {
                return Probe {
                    available: false,
                    reason: Some(error.to_string()),
                    version: env!("CARGO_PKG_VERSION").into(),
                    profile_rev: unprobed_revision(plan).into(),
                    checkout_rev: None,
                    model: None,
                }
            }
        };
        // A Work round reads its checkout at the commit it was admitted on;
        // a chat turn reads it as it is now.
        let checkout_rev = (plan && target.is_work).then(|| target.pinned_checkout.map(str::to_owned)).flatten();
        let identity = json!([
            self.feature_digest,
            target.profile,
            model,
            target.mode.interaction,
            target.mode.runtime,
            target.workspace,
            checkout_rev
        ]);
        Probe {
            available: true,
            reason: None,
            version: env!("CARGO_PKG_VERSION").into(),
            profile_rev: blake3::hash(identity.to_string().as_bytes()).to_hex().to_string(),
            checkout_rev,
            model: Some(model),
        }
    }

    async fn run(&self, turn: DriverTurn<'_>) -> Result<DriverOutcome> {
        let DriverInput::Local { request: req, stop_requested } = turn.input else {
            bail!("the builtin harness runs only in the session's window")
        };
        let (decision, key) = (turn.decision, turn.key);
        let selected = decision
            .candidates
            .iter()
            .find(|c| Some(&c.profile_id) == decision.selected.as_ref())
            .context("missing selected candidate")?;
        let grant = self.ledger.attempt(key)?.context("missing attempt")?.scope;
        // A step of a Work round's graph holds what its round does.
        let step = req.parent.as_ref().and_then(|p| p.round.as_ref());
        let round_shell = match (&req.round, step) {
            (Some(round), _) => round.owner.limits().standing_shell,
            (None, Some(step)) => step.standing_shell,
            (None, None) => false,
        };
        let consent = Consent { round_shell, session: false };
        // Only a Work round's plan attempt is admitted on a pinned checkout.
        let pinned = decision.workspace.as_deref().zip(selected.checkout_revision.as_deref());
        let tools = match (&req.round, pinned) {
            (Some(round), Some((path, revision))) => {
                let granted = req.agent.registry().execution_snapshot(&round.lease);
                Some(round.owner.pinned_tools(granted, path, revision).await?)
            }
            // A Work round sees its whole grant, as its loop takes it: the
            // gate decides what asks, for the round's own calls and its
            // graph's tool leaves alike. A step of its graph sees what its
            // lease grants, as its loop takes it too.
            (Some(_), None) => None,
            (None, _) if step.is_some() => None,
            (None, _) => {
                // A chat turn's tools work in the checkout it named, else in
                // its topic's workspace, as it is now; the gate decides what
                // asks, and in plan the turn sees only reads.
                let workspace = match req.selection.workspace {
                    Some(_) => decision.workspace.as_deref(),
                    None => req.chat_workspace_root.as_deref(),
                };
                workspace
                    .map(|workspace| req.agent.workspace_tools_snapshot(workspace, req.context.user_turn()))
                    .transpose()?
            }
        };
        let native = NativeAttempt {
            grant: grant.clone(),
            key: key.clone(),
            ledger: self.ledger.clone(),
            tools,
            consent,
            round: req.round.as_ref().map(|r| r.lease.clone()).or_else(|| step.map(|s| s.lease.clone())),
            profile: selected.profile.clone(),
            features: req.agent.features().clone(),
            stop: turn.stop.clone(),
        };
        let local = req.turn.attempt_turn();
        let previous_items = req.context.projected_turn().await.0.items.len();
        let mut prefixes = req.prefixes.clone();
        if req.round.is_none() {
            // The answer depends on the message it answers; recalled memories are no source.
            req.context.add_context_sources(vec![req.context.user.pin.clone()]).await?;
        }
        if req.recall_memory {
            // Personal memories go only where this turn's model may take
            // session content: a profile can pin one on another provider.
            let pinned = selected.profile.as_ref().and_then(|p| p.model.as_ref());
            let personal = self.models.agent_route_trusted(false, pinned);
            let query = crate::llm::types::content_parts_text(req.canonical);
            if let Some(memories) = req.context.coordinator.memory_prefix(&query, personal).await? {
                prefixes.push(ChatContentPart::text(memories));
            }
        }
        let model_parts = req
            .context
            .coordinator
            .frozen_model_parts(req.canonical, &req.context.user_parts, req.model_parts.clone())
            .await?;
        if stop_requested()? {
            return Ok(DriverOutcome::Finished {
                phase: AttemptPhase::Cancelled,
                report: AttemptReport { not_started: true, ..AttemptReport::error("cancelled before native model") },
            });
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
        // Once the host cancels `stop`, the loop is aborted and ends as it
        // reports. Should the host's check itself fail, the host ends the
        // attempt on that error, whatever this run reports.
        let result = tokio::select! {
            biased;
            out = &mut task => out,
            _ = turn.stop.cancelled() => {
                local.abort();
                task.await
            }
        };
        *req.context.attempt.write().unwrap_or_else(|e| e.into_inner()) = None;
        // A builtin attempt always ends in its real phase. Usage that could not be
        // confirmed stays unknown in the attempt's meter; a successor under a hard budget
        // refuses to dispatch on unknown prior spend (`remaining_budget`), and a round's
        // owner keeps its own uncertainty in its meter.
        let (phase, error) = match result {
            Ok(()) => (AttemptPhase::Settled, None),
            Err(e) if local.is_aborted() => (AttemptPhase::Cancelled, Some(format!("cancelled: {e}"))),
            Err(e) => (AttemptPhase::Failed, Some(e.to_string())),
        };
        let mut report = AttemptReport { projection: Some(OutcomeProjection::Live), error, ..Default::default() };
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
        Ok(DriverOutcome::Finished { phase, report })
    }

    /// Never asked: nothing of a builtin attempt outlives the daemon.
    async fn observe(&self, _: &AttemptRecord) -> Option<DriverOutcome> {
        None
    }
}
