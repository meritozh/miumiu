//! Drain a scoped driver to a verified terminal receipt before settling the attempt.
use super::*;
use crate::agent::types::TokenUsage;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

impl AttemptCoordinator {
    pub(in crate::harness) async fn external(
        &self,
        req: &TurnRequest<'_>,
        driver: ExternalDriver,
        decision: &RoutingDecision,
        key: &AttemptKey,
        pkg: Package,
        resume: Option<NativeBinding>,
    ) -> Result<AttemptRecord> {
        let root = decision.workspace.as_ref().context("checkout missing")?;
        let rev = decision
            .profile_rev
            .as_ref()
            .context("profile revision missing")?;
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
        let mut usage = None;
        let mut outcome = None;
        let mut events_open = true;
        let mut check_interval = tokio::time::interval(std::time::Duration::from_millis(100));
        check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ingress_error = None;
        // Keep draining protocol events until the adapter has closed all its resources.
        while outcome.is_none() || events_open {
            tokio::select! {
                event=rx.recv(),if events_open=>match event {
                    Some(ExternalEvent::Accepted{binding})=>{
                        if let Err(error)=self.ledger.accepted(key,Some(binding)) {cancel.cancel();ingress_error=Some(error);}
                    }
                    Some(ExternalEvent::Evidence{path,commit,blob,offset,text,ack})=>{
                        let saved=(||->Result<()>{
                            ensure!(decision.candidates.iter().find(|c|Some(&c.profile_id)==decision.selected.as_ref()).and_then(|c|c.checkout_revision.as_ref())==Some(&commit),"evidence outside frozen checkout");
                            ensure!(!self.should_stop(req,key)?,"evidence release stopped");
                            let owner=&req.context.coordinator;
                            let guard=owner.database.context(owner.access(Some(&req.run),Actor::System))?;
                            let _sources=guard.validate_current_guard(&pkg.sources,None,Some(pkg.epoch))?;
                            let name=format!("git-{}",blake3::hash(&serde_json::to_vec(&(&path,&blob,offset))?).to_hex());
                            let content=serde_json::to_string(&json!({"path":path,"commit":commit,"blob":blob,"offset":offset,"text":text}))?;
                            self.ledger.artifact(key,&name,&content)?;
                            Ok(())
                        })();
                        let _=ack.send(saved.as_ref().map(|_|()).map_err(|e|e.to_string()));
                        if let Err(error)=saved {cancel.cancel();ingress_error=Some(error);}
                    }
                    Some(ExternalEvent::Progress{text})=>{
                        if !cancel.is_cancelled() { draft.append(&text); }
                    }
                    Some(ExternalEvent::Usage{input_tokens,output_tokens})=>{
                        usage=Some(TokenUsage{input_tokens,output_tokens,total_tokens:input_tokens.saturating_add(output_tokens),..Default::default()});
                    }
                    None=>events_open=false,
                },
                result=&mut task,if outcome.is_none()=>outcome=Some(result),
                _=check_interval.tick(),if outcome.is_none()=>{
                    let check=async {
                        Ok::<_,anyhow::Error>(self.should_stop(req,key)? || req.context.coordinator.availability_epoch().await?!=pkg.epoch)
                    }.await;
                    match check {
                        Ok(false) if !cancel.is_cancelled() && draft.changed() => {
                            match self.ledger.snapshot(&key.run_id) {
                                Ok(Some(snapshot))=>if let Some(preview)=draft.publish(&snapshot,pkg.epoch) {
                                    req.turn.publish(AgentEvent::HarnessDraft{draft:preview});
                                },
                                Ok(None)=>cancel.cancel(),
                                Err(e)=>{cancel.cancel();ingress_error=Some(e);}
                            }
                        }
                        Ok(false)=>{},Ok(true)=>cancel.cancel(),Err(e)=>{cancel.cancel();ingress_error=Some(e);}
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
                let available = req.context.coordinator.availability_epoch().await?;
                if available != pkg.epoch {
                    return self.ledger.finish(
                        key,
                        AttemptPhase::Cancelled,
                        AttemptReport { error: Some("disclosure changed before settlement".into()), usage, ..Default::default() },
                    );
                }
                let artifact = self.ledger.artifact(key, "answer", &text)?;
                #[cfg(feature = "feature-work")]
                let proposal = if let (Some(review), Some(work)) = (req.review, req.work) {
                    let expected_commit = decision
                        .candidates
                        .iter()
                        .find(|c| Some(&c.profile_id) == decision.selected.as_ref())
                        .and_then(|c| c.checkout_revision.as_deref());
                    let prepared: std::result::Result<_, String> = async {
                        let checkout = checkout::Checkout::open(root).await.map_err(|e| e.to_string())?;
                        if expected_commit != Some(checkout.commit.as_str()) {
                            return Err("checkout changed since dispatch".into());
                        }
                        review.prepare_report(work, &key.attempt_id, &text, &checkout).await.map_err(|e| e.to_string())
                    }
                    .await;
                    match prepared {
                        Ok(draft) => Some(draft),
                        Err(err) => {
                            return self.ledger.finish(
                                key,
                                AttemptPhase::Failed,
                                AttemptReport {
                                    error: Some(format!("invalid work report: {err}")),
                                    artifact: Some(artifact),
                                    projection: Some("external".into()),
                                    usage,
                                    ..Default::default()
                                },
                            );
                        }
                    }
                } else {
                    None
                };
                #[cfg(not(feature = "feature-work"))]
                let proposal: Option<crate::work::ReportDraft> = {
                    if req.work.is_some() {
                        return self.ledger.finish(
                            key,
                            AttemptPhase::Failed,
                            AttemptReport {
                                error: Some("invalid work report: work feature unavailable".into()),
                                artifact: Some(artifact),
                                projection: Some("external".into()),
                                usage: usage.clone(),
                                ..Default::default()
                            },
                        );
                    }
                    None
                };
                (
                    AttemptPhase::Settled,
                    AttemptReport {
                        artifact: Some(artifact),
                        work_proposal: proposal,
                        usage: usage.clone(),
                        projection: Some("external".into()),
                        ..Default::default()
                    },
                )
            }
            ExternalOutcome::NotStarted { reason } => (
                AttemptPhase::Failed,
                AttemptReport { error: Some(reason), not_started: true, ..Default::default() },
            ),
            ExternalOutcome::Failed { reason } => (
                AttemptPhase::Failed,
                AttemptReport { error: Some(reason), usage: usage.clone(), ..Default::default() },
            ),
            ExternalOutcome::Cancelled => (
                AttemptPhase::Cancelled,
                AttemptReport { error: Some("cancelled by driver".into()), usage: usage.clone(), ..Default::default() },
            ),
            ExternalOutcome::NeedsReconciliation { reason } => (
                AttemptPhase::NeedsReconciliation,
                AttemptReport { error: Some(reason), usage: usage.clone(), ..Default::default() },
            ),
        };
        if phase == AttemptPhase::Settled {
            let owner = &req.context.coordinator;
            let store = owner
                .database
                .context(owner.access(Some(&req.run), Actor::System))?;
            if store
                .validate_current_guard(&pkg.sources, None, Some(pkg.epoch))
                .is_err()
            {
                return self.ledger.finish(
                    key,
                    AttemptPhase::Cancelled,
                    AttemptReport { error: Some("authorization changed before settlement".into()), usage, ..Default::default() },
                );
            }
        }
        self.ledger.finish(key, phase, report)
    }
}
