//! Translate the running harness's attempt envelope to the external port.
use super::Env;
use crate::{
    agents::acp::{self, AcpDriver},
    harness::{driver::*, ledger::AttemptRecord},
    kernel::ports::{self, ExternalAgent, ExternalEnd, ExternalSpec, ExternalTarget, Observed},
    tools::sandbox::Sandbox,
};
use anyhow::{Context, Result};
use miumiu_contracts::permission::EffectiveMode;
use miumiu_core::{brief::Disclosure, session::EffectKey};
use std::sync::Arc;
use tokio::sync::mpsc;

pub(crate) fn driver_for(
    id: &str,
    entry: &plugin_config::HarnessEntry,
    env: &Env,
    sandbox: &Arc<Sandbox>,
) -> Arc<dyn HarnessDriver> {
    acp::driver_for(id, entry, env, sandbox)
}

#[async_trait::async_trait]
impl HarnessDriver for AcpDriver {
    fn id(&self) -> &str {
        self.id()
    }
    fn traits(&self) -> &DriverTraits {
        self.traits()
    }
    fn resumes_in(&self, mode: &EffectiveMode) -> bool {
        self.resumes_in(mode)
    }

    async fn probe(&self, target: &ProbeTarget<'_>) -> Probe {
        let result = match target.workspace {
            Some(cwd) => {
                ExternalAgent::probe(
                    self,
                    &ExternalTarget {
                        profile: self.id().into(),
                        cwd: cwd.to_owned(),
                        mode: target.mode,
                    },
                )
                .await
            }
            None => Err(anyhow::anyhow!("an ACP agent needs a workspace directory")),
        };
        match result {
            Ok(p) => Probe {
                available: true,
                reason: None,
                version: p.version,
                profile_rev: p.profile_rev,
                checkout_rev: p.checkout_rev,
                model: None,
            },
            Err(e) => Probe {
                available: false,
                reason: Some(format!("{e:#}")),
                version: "unknown".into(),
                profile_rev: String::new(),
                checkout_rev: None,
                model: None,
            },
        }
    }

    async fn run(&self, turn: DriverTurn<'_>) -> Result<DriverOutcome> {
        let DriverInput::Disclosed {
            package,
            resume,
            reach,
        } = turn.input
        else {
            return Ok(DriverOutcome::NotStarted {
                reason: "an ACP agent takes only disclosed text".into(),
            });
        };
        let Some(cwd) = turn.decision.workspace.clone() else {
            return Ok(DriverOutcome::NotStarted {
                reason: "an ACP agent needs a workspace directory".into(),
            });
        };
        let spec = ExternalSpec {
            target: ExternalTarget {
                profile: self.id().into(),
                cwd,
                mode: turn.mode,
            },
            probe: ports::Probe {
                resumable: self.resumes_in(&turn.mode),
                version: String::new(),
                profile_rev: turn.decision.profile_rev.clone().unwrap_or_default(),
                checkout_rev: None,
            },
            key: EffectKey(turn.key.attempt_id.parse()?),
            reach,
        };
        let input = Disclosure {
            prompt: package.prompt.clone(),
            through: 0,
        };
        let (events, mut stream) = mpsc::channel(16);
        let run = self.prompt(&spec, resume.as_ref(), input, events, turn.stop);
        let forward = async move {
            while let Some(event) = stream.recv().await {
                let Some(event) = translate(event) else {
                    continue;
                };
                turn.events
                    .send(event)
                    .await
                    .context("attempt event sink closed")?;
            }
            anyhow::Ok(())
        };
        let (end, sent) = tokio::join!(run, forward);
        sent?;
        Ok(match end? {
            ExternalEnd::Answered { text, binding } => DriverOutcome::Answered { text, binding },
            ExternalEnd::NotStarted { reason } => DriverOutcome::NotStarted { reason },
            ExternalEnd::Failed { reason } => DriverOutcome::Failed { reason },
            ExternalEnd::ResumeRefused { reason } => DriverOutcome::ResumeRefused { reason },
            ExternalEnd::Cancelled => DriverOutcome::Cancelled,
            ExternalEnd::NeedsReconciliation { reason } => {
                DriverOutcome::NeedsReconciliation { reason }
            }
        })
    }

    async fn observe(&self, _: &AttemptRecord) -> Option<DriverOutcome> {
        None
    }
}

fn translate(event: Observed) -> Option<DriverEvent> {
    Some(match event {
        // The legacy coordinator already committed the attempt UUID.
        Observed::Prepared { permit, .. } => {
            let _ = permit.send(());
            return None;
        }
        Observed::Accepted { binding, .. } => DriverEvent::Accepted { binding },
        Observed::Draft { text } => DriverEvent::Draft { text },
        Observed::Usage {
            input_tokens,
            output_tokens,
        } => DriverEvent::Usage {
            input_tokens,
            output_tokens,
        },
        Observed::Activity { call } => DriverEvent::Activity { call },
        Observed::ContextUsage { used, size } => DriverEvent::ContextUsage { used, size },
        Observed::Decided {
            id,
            description,
            allowed,
        } => DriverEvent::Decided {
            id,
            description,
            allowed,
        },
        Observed::Permission { ask, answer } => DriverEvent::Approval {
            request: ask,
            answer,
        },
        Observed::Widened { reason } => DriverEvent::Widened { reason },
    })
}
