//! Native dispatch gates share the same fence as controls. Each effect passes
//! the builtin gate at the attempt's mode: it runs, waits for the owner, or
//! is refused.
use super::ledger::{ApprovalPhase, ApprovalRequest, AttemptKey, AttemptLedger, AttemptPhase};
use super::permission::{approval_expiry, builtin_gate, exposes, Asker, Consent, Gate};
use crate::runtime::{context::ContextTurn, execution::ExecutionHandle};
use crate::tools::registry::ToolSetSnapshot;
use crate::tools::types::{ApprovalClass, Tool, ToolHandler, ToolOutcome};
use anyhow::{bail, ensure, Context, Result};
use miumiu_contracts::harness::ChildCall;
use miumiu_contracts::permission::RequestKind;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct NativeAttempt {
    pub profile: Option<super::HarnessProfile>,
    pub grant: super::ledger::AttemptScope,
    pub ledger: AttemptLedger,
    pub key: AttemptKey,
    pub tools: Option<ToolSetSnapshot>,
    /// What the owner consented to beyond the attempt's mode.
    pub consent: Consent,
    /// The lease of the round the attempt runs for, or of the round whose
    /// graph step it runs; none for a chat turn, whose owner answers in the
    /// chat, or for another child call.
    pub round: Option<ExecutionHandle>,
    /// The features its turn runs with: the most its tools, and the agent
    /// calls they make, may use.
    pub features: Arc<crate::features::FeatureSnapshot>,
    /// Cancelled once the host stops the attempt: the agent calls its tools
    /// make stop with it.
    pub stop: tokio_util::sync::CancellationToken,
}

impl NativeAttempt {
    /// Keeps of `snapshot` only the tools the attempt may see: those its
    /// grant names, and in plan only those that never ask.
    pub fn visible(&self, snapshot: &mut ToolSetSnapshot) {
        if let Some(allow) = &self.grant.tools {
            snapshot.retain_names(allow);
        }
        let mode = self.grant.mode;
        snapshot.retain(|tool| exposes(&tool.effect, &mode));
    }

    pub fn model_intent(
        &self,
        id: &str,
        binding: Value,
        claims: Vec<mmdb::NamespacedStateMutation>,
    ) -> Result<()> {
        self.ledger.model_intent(&self.key, id, binding, claims)
    }

    pub fn check(&self) -> Result<()> {
        let current = self
            .ledger
            .current(&self.key.run_id)?
            .context("attempt missing")?;
        ensure!(
            current.key == self.key && current.phase == AttemptPhase::Running,
            "attempt cancelled or fenced"
        );
        Ok(())
    }

    async fn with_sources<T>(
        &self,
        ctx: &ContextTurn,
        commit: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut pins = ctx.context_sources().await;
        if !pins.contains(&ctx.user.pin) {
            pins.push(ctx.user.pin.clone());
        }
        let epoch = ctx.window_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let owner = &ctx.coordinator;
        let store = owner
            .database
            .context(owner.access(Some(&ctx.run), mmdb::Actor::System))?;
        let _sources = store.validate_current_guard(&pins, None, Some(epoch))?;
        self.check()?;
        commit()
    }

    pub async fn before_read(&self, ctx: &ContextTurn) -> Result<()> {
        self.with_sources(ctx, || Ok(())).await
    }

    pub async fn before_effect(
        &self,
        ctx: &ContextTurn,
        id: &str,
        tool: &Tool,
        input: &Value,
    ) -> Result<Option<Arc<dyn ToolHandler>>> {
        let record = self
            .ledger
            .current(&self.key.run_id)?
            .context("attempt missing")?;
        let identity = |input: &Value| -> Result<String> {
            Ok(blake3::hash(&serde_json::to_vec(&(
                &self.key,
                &record.scope,
                &ctx.run.feature_digest,
                &tool.name,
                input,
            ))?)
            .to_hex()
            .to_string())
        };
        let gate = builtin_gate(&tool.effect, &self.grant.mode, self.consent);
        if gate == Gate::Refuse {
            bail!("a plan attempt cannot run {}", tool.name);
        }
        let ask = gate == Gate::Ask;
        let capture = || -> Result<_> {
            let prepared = if ask {
                tool.handler.prepare_approval(input)?
            } else {
                None
            };
            let (effective, description, handler) = match prepared {
                Some(p) => (p.effective_input, p.description, Some(p.handler)),
                None => (
                    tool.handler.effect_input(input)?,
                    format!("{} · {}", tool.name, tool.description),
                    None,
                ),
            };
            let subject = format!("{}:{}", tool.name, blake3::hash(&serde_json::to_vec(&effective)?).to_hex());
            Ok((identity(&effective)?, description, handler, subject))
        };
        let (digest, description, handler, subject) = capture()?;
        let child = tool.handler.calls_child().then(|| ChildCall::of(&ctx.run.run_id, id));
        // What the owner accepted for the rest of the session runs on its
        // pinned target without asking again; a child call asks under the
        // session at the root of its chain.
        let consented = ask && self.ledger.session_consents(record.root_session(), &subject)?;
        let consent = Consent { session: consented, ..self.consent };
        if builtin_gate(&tool.effect, &self.grant.mode, consent) == Gate::Allow {
            self.with_sources(ctx, || self.ledger.action_started(&self.key, id, &digest, child.as_ref()))
                .await?;
            return Ok(handler);
        }
        let asker = match &self.round {
            None => Asker::Chat,
            Some(lease) => Asker::Round {
                active_left_ms: lease.active_left().map(|left| i64::try_from(left.as_millis()).unwrap_or(i64::MAX)),
            },
        };
        let expires = approval_expiry(chrono::Utc::now().timestamp_millis(), self.grant.deadline_ms, asker);
        let description = description
            .chars()
            .filter(|c| !c.is_control())
            .take(512)
            .collect::<String>();
        let kind = match tool.effect.approval {
            ApprovalClass::WorkspaceEdit => RequestKind::FileChange,
            ApprovalClass::Child | ApprovalClass::Internal | ApprovalClass::Command => RequestKind::Command,
        };
        let request = ApprovalRequest {
            id,
            digest: &digest,
            kind,
            subject: &subject,
            description: &description,
            expires_at_ms: expires,
        };
        self.with_sources(ctx, || self.ledger.request_approval(&self.key, &request))
            .await?;
        loop {
            self.check()?;
            let record = self
                .ledger
                .current(&self.key.run_id)?
                .context("attempt missing")?;
            let decision = record
                .approvals
                .iter()
                .find(|a| a.approval_id == id)
                .context("approval missing")?;
            if chrono::Utc::now().timestamp_millis() >= expires {
                self.ledger
                    .invalidate_approval(&self.key, id, &digest, "expired")?;
                anyhow::bail!("approval expired");
            }
            match decision.phase {
                ApprovalPhase::Approved => {
                    // Resolve the real handler's effective target a second time.
                    // A conflicting approval cannot release the original action.
                    let valid = capture().is_ok_and(|(current, ..)| current == digest);
                    if !valid {
                        self.ledger.invalidate_approval(
                            &self.key,
                            id,
                            &digest,
                            "target_changed",
                        )?;
                        anyhow::bail!("approved tool target changed");
                    }
                    let release = self
                        .with_sources(ctx, || self.ledger.release_approval(&self.key, id, &digest, child.as_ref()))
                        .await;
                    if let Err(error) = release {
                        self.ledger
                            .invalidate_approval(&self.key, id, &digest, "grant_changed")?;
                        return Err(error);
                    }
                    return Ok(handler);
                }
                ApprovalPhase::Pending => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(1),
                        self.ledger.notified(),
                    )
                    .await;
                }
                _ => anyhow::bail!("action approval denied or invalidated"),
            }
        }
    }

    pub fn receipt(
        &self,
        id: &str,
        outcome: ToolOutcome,
        source: Option<mmdb::context::RecordPin>,
    ) -> Result<()> {
        if outcome == ToolOutcome::EffectUnknown {
            self.ledger.record_event(
                &self.key,
                &format!("effect-unknown-{id}"),
                "action_unconfirmed",
                json!({ "id": id, "outcome": outcome, "source": source }),
            )?;
            self.ledger.finish(
                &self.key,
                AttemptPhase::NeedsReconciliation,
                super::ledger::AttemptReport {
                    projection: Some(super::ledger::OutcomeProjection::Live),
                    error: Some("tool effect could not be verified".into()),
                    action_id: Some(id.into()),
                    source,
                    ..Default::default()
                },
            )?;
        } else {
            self.record_receipt(id, outcome, source)?;
        }
        Ok(())
    }

    /// Records how the effect `id` ended on the attempt, and nothing more:
    /// an unknown effect stays with whoever reconciles it.
    pub fn record_receipt(
        &self,
        id: &str,
        outcome: ToolOutcome,
        source: Option<mmdb::context::RecordPin>,
    ) -> Result<()> {
        self.ledger.action_finished(&self.key, id, json!({ "outcome": outcome, "source": source }))
    }
}

/// The harness attempt that dispatched a tool call, and the turn it runs in.
/// A call that starts effects of its own, a Work graph's tool leaves, puts
/// each through this attempt's gate as the turn's own calls go
/// (`before_effect`), so their approvals, intents and receipts are this
/// attempt's.
#[derive(Clone)]
pub(crate) struct DispatchAttempt {
    pub(crate) attempt: NativeAttempt,
    pub(crate) turn: Arc<ContextTurn>,
}

impl std::fmt::Debug for DispatchAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchAttempt")
            .field("attempt", &self.attempt.key)
            .field("run", &self.turn.run.run_id)
            .finish_non_exhaustive()
    }
}
