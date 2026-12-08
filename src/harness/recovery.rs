//! Recovery observes the original binding. It never resends a model request.
use super::{coordinator::AttemptCoordinator, drivers::*, ledger::*};
use crate::runtime::{context::ContextCoordinator, run::RunEngine};
use anyhow::{Context, Result};
use std::sync::Arc;

impl AttemptCoordinator {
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
            #[cfg(feature = "feature-work")]
            {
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
            #[cfg(not(feature = "feature-work"))]
            {
                anyhow::ensure!(record.work.is_none(), "Work scope unavailable");
                self.observe(&record, &RunEngine::new(self.store.clone()))
                    .await?;
            }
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
        #[cfg(feature = "feature-work")] work: Option<&Arc<crate::work::WorkRuntime>>,
        #[cfg_attr(not(feature = "feature-work"), allow(unused_variables))] runs: &RunEngine,
    ) -> Result<()> {
        let Some(driver) = record
            .decision
            .selected
            .as_deref()
            .and_then(|id| self.registry.driver(id))
        else {
            return Ok(());
        };
        let Some(binding) = record.native.clone() else {
            return Ok(());
        };
        let workspace = record.scope.workspace.clone().context("missing workspace scope")?;
        let observed = driver
            .observe(&self.registry.state_root, &workspace, &binding)
            .await;
        let (phase, report) = match observed {
            None => {
                if record.phase != AttemptPhase::NeedsReconciliation {
                    self.ledger().finish(
                        &record.key,
                        AttemptPhase::NeedsReconciliation,
                        AttemptReport {
                            error: Some("original execution can no longer be observed".into()),
                            ..Default::default()
                        },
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
                #[cfg(feature = "feature-work")]
                let proposal = if let (Some(runtime), Some(owner)) = (work, record.work) {
                    let frame = runs.reserved_input(&record.key.run_id)?;
                    let spec = runtime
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
                #[cfg(not(feature = "feature-work"))]
                let proposal: Option<crate::work::ReportDraft> = {
                    anyhow::ensure!(record.work.is_none(), "Work scope unavailable");
                    None
                };
                (
                    AttemptPhase::Settled,
                    AttemptReport {
                        projection: Some("external".into()),
                        artifact: Some(artifact),
                        work_proposal: proposal,
                        observed: true,
                        ..Default::default()
                    },
                )
            }
            Some(ExternalOutcome::Failed { reason } | ExternalOutcome::NotStarted { reason }) => {
                (
                    AttemptPhase::Failed,
                    AttemptReport {
                        projection: Some("external".into()),
                        error: Some(reason),
                        observed: true,
                        ..Default::default()
                    },
                )
            }
            Some(ExternalOutcome::Cancelled) => (
                AttemptPhase::Cancelled,
                AttemptReport {
                    projection: Some("external".into()),
                    error: Some("driver confirmed cancellation".into()),
                    observed: true,
                    ..Default::default()
                },
            ),
            Some(ExternalOutcome::NeedsReconciliation { .. }) => return Ok(()),
        };
        if phase == AttemptPhase::Settled {
            let context = self
                .context
                .get()
                .and_then(std::sync::Weak::upgrade)
                .context("restored context unavailable")?;
            let store = context
                .database
                .context(context.access(None, mmdb::native_memory::Actor::System))?;
            if store.validate_current_guard(&record.scope.sources, None, None).is_err() {
                self.ledger().finish(
                    &record.key,
                    AttemptPhase::Cancelled,
                    AttemptReport {
                        error: Some("original source authorization expired".into()),
                        observed: true,
                        ..Default::default()
                    },
                )?;
                return Ok(());
            }
        }
        self.ledger().finish(&record.key, phase, report)?;
        Ok(())
    }

    pub(super) async fn project_reconciliation(&self, key: &AttemptKey) -> Result<()> {
        let context = self
            .context
            .get()
            .and_then(std::sync::Weak::upgrade)
            .context("context owner unavailable")?;
        #[cfg(feature = "feature-work")]
        let work = self.work.get().and_then(std::sync::Weak::upgrade);
        #[cfg(not(feature = "feature-work"))]
        let work: Option<Arc<()>> = None;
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
