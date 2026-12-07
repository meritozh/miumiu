//! Recovery observes the original binding. It never resends a model request.
use super::{coordinator::AttemptCoordinator, drivers::*, ledger::*};
use crate::runtime::{context::ContextCoordinator, run::RunEngine};
use anyhow::{Context, Result};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};

impl AttemptCoordinator {
    pub(crate) async fn restore(
        &self,
        context: &Arc<ContextCoordinator>,
        runs: &RunEngine,
        work: Option<&Arc<crate::work::WorkRuntime>>,
    ) -> Result<()> {
        self.context.get_or_init(|| Arc::downgrade(context));
        if let Some(work) = work {
            self.work_runtime.get_or_init(|| Arc::downgrade(work));
        }
        for record in self.ledger().unresolved()? {
            if record.work.is_some() != work.is_some() {
                continue;
            }
            if let Err(error) = self.observe(&record, work, runs).await {
                tracing::warn!(attempt_id=%record.key.attempt_id,%error,"could not verify prior execution")
            }
        }
        self.ledger()
            .replay_projections(&self.store, runs, context)
            .await
    }

    /// Reinspect an acknowledged original operation without acquiring a new
    /// fence. A missing receipt leaves its original lease in reconciliation.
    pub async fn refresh_observation(&self, key: &AttemptKey) -> Result<AttemptPhase> {
        let record = self
            .ledger()
            .current(&key.run_id)?
            .filter(|a| a.key == *key)
            .context("stale_fence")?;
        if record.phase == AttemptPhase::NeedsReconciliation {
            let runtime = self.work_runtime.get().and_then(std::sync::Weak::upgrade);
            anyhow::ensure!(
                record.work.is_none() || runtime.is_some(),
                "Work scope unavailable"
            );
            self.observe(
                &record,
                runtime.as_ref(),
                &RunEngine::new(self.store.clone()),
            )
            .await?;
        }
        let current = self
            .ledger()
            .current(&key.run_id)?
            .filter(|a| a.key == *key)
            .context("stale_fence")?;
        if current.phase.is_terminal() && current.handoff.is_none() {
            self.project_reconciliation(key).await?;
        }
        Ok(current.phase)
    }

    async fn observe(
        &self,
        record: &AttemptRecord,
        work: Option<&Arc<crate::work::WorkRuntime>>,
        runs: &RunEngine,
    ) -> Result<()> {
        let Some(driver) = record.decision["selected"]
            .as_str()
            .and_then(|id| self.registry.driver(id))
        else {
            return Ok(());
        };
        let Some(native) = record.native.clone() else {
            return Ok(());
        };
        let binding = serde_json::from_value(native)?;
        let workspace: PathBuf = serde_json::from_value(record.scope["workspace"].clone())?;
        let observed = driver
            .observe(&self.registry.state_root, &workspace, &binding)
            .await;
        let (phase, report) = match observed {
            None => {
                if record.phase != AttemptPhase::NeedsReconciliation {
                    self.ledger().finish(
                        &record.key,
                        AttemptPhase::NeedsReconciliation,
                        json!({"error":"original execution can no longer be observed"}),
                    )?;
                }
                return Ok(());
            }
            Some(ExternalOutcome::Completed {
                text,
                binding: recovered,
            }) => {
                anyhow::ensure!(
                    recovered == binding,
                    "recovered result changed native binding"
                );
                let artifact = self.ledger().artifact(&record.key, "answer", &text)?;
                let proposal = if let (Some(runtime), Some(owner)) = (work, record.work) {
                    let frame = runs.reserved_input(&record.key.run_id)?;
                    let spec = runtime
                        .engine
                        .store
                        .spec(owner.work_id, frame.spec_revision)?;
                    let review = crate::work::harness::WorkReview::new(
                        runtime.clone(),
                        &spec.definition,
                        None,
                    );
                    anyhow::ensure!(
                        review.root.as_ref() == Some(&workspace)
                            && review.external_exclusion.is_none(),
                        "Work grant no longer covers original checkout"
                    );
                    let checkout = checkout::Checkout::open(&workspace).await?;
                    Some(
                        review
                            .prepare_report(&frame, &record.key.attempt_id, &text, &checkout)
                            .await?,
                    )
                } else {
                    None
                };
                (
                    AttemptPhase::Settled,
                    json!({"projection":"external","artifact":artifact,"work_proposal":proposal,"observed":true}),
                )
            }
            Some(ExternalOutcome::Failed { reason } | ExternalOutcome::NotStarted { reason }) => {
                (
                    AttemptPhase::Failed,
                    json!({"projection":"external","error":reason,"observed":true}),
                )
            }
            Some(ExternalOutcome::Cancelled) => (
                AttemptPhase::Cancelled,
                json!({"projection":"external","error":"driver confirmed cancellation","observed":true}),
            ),
            Some(ExternalOutcome::NeedsReconciliation { .. }) => return Ok(()),
        };
        if phase == AttemptPhase::Settled {
            let context = self
                .context
                .get()
                .and_then(std::sync::Weak::upgrade)
                .context("restored context unavailable")?;
            let pins: Vec<mmdb::context::RecordPin> =
                serde_json::from_value(record.scope["sources"].clone())?;
            let store = context
                .database
                .context(context.access(None, mmdb::native_memory::Actor::System))?;
            match store.validate_current_guard(&pins, None, None) {
                Ok(_guard) => {
                    self.ledger().finish(&record.key, phase, report)?;
                }
                Err(_) => {
                    self.ledger().finish(
                        &record.key,
                        AttemptPhase::Cancelled,
                        json!({"error":"original source authorization expired","observed":true}),
                    )?;
                }
            };
        } else {
            self.ledger().finish(&record.key, phase, report)?;
        }
        Ok(())
    }

    pub(super) async fn project_reconciliation(&self, key: &AttemptKey) -> Result<()> {
        let context = self
            .context
            .get()
            .and_then(std::sync::Weak::upgrade)
            .context("context owner unavailable")?;
        let work = self.work.get().and_then(std::sync::Weak::upgrade);
        self.ledger()
            .project_control(
                &self.store,
                &RunEngine::new(self.store.clone()),
                &context,
                work.as_deref(),
                key,
            )
            .await
    }
}
