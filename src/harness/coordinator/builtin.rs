//! Run one fenced native attempt through the existing scoped model and tool host.
use super::*;
use crate::harness::native::NativeAttempt;
use crate::{agent::prompt::PromptRequest, features::KNOWLEDGE_MEMORY};

impl AttemptCoordinator {
    pub(in crate::harness) async fn native(
        &self,
        req: &TurnRequest<'_>,
        decision: &RoutingDecision,
        key: &AttemptKey,
    ) -> Result<AttemptRecord> {
        let selected = decision
            .candidates
            .iter()
            .find(|c| Some(&c.profile_id) == decision.selected.as_ref())
            .context("missing selected candidate")?;
        let grant = EffectiveGrant::from_attempt(
            &self.ledger.attempt(key)?.context("missing attempt grant")?,
        )?;
        let read_only = grant.read_only;
        let approve_writes = grant.approve_writes;
        let tools = if let (Some(path), Some(revision)) = (
            decision.workspace.as_deref(),
            selected.checkout_revision.as_deref(),
        ) {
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
            Some(
                req.agent
                    .bounded_tools(decision.workspace.as_deref(), read_only)?,
            )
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
                    session_id: req.run.thread_id.clone(),
                },
            );
            prefixes.extend(prompt.ephemeral.into_iter().map(ChatContentPart::text));
            if req.features.contains_feature_id(KNOWLEDGE_MEMORY) {
                let (prefix, sources) = req
                    .context
                    .coordinator
                    .recall_prefix_with_sources(
                        &req.run,
                        crate::llm::types::content_parts_text(req.canonical),
                        Some(req.context.user.pin.clone()),
                    )
                    .await?;
                req.context.add_context_sources(sources).await?;
                prefixes.push(ChatContentPart::text(prefix));
            }
        }
        let model_parts = req
            .context
            .coordinator
            .frozen_model_parts(
                req.canonical,
                &req.context.user_parts,
                req.model_parts.clone(),
            )
            .await?;
        if self.should_stop(req, key)? {
            return self.ledger.finish(
                key,
                AttemptPhase::Cancelled,
                AttemptReport {
                    error: Some("cancelled before native model".into()),
                    not_started: true,
                    ..Default::default()
                },
            );
        }
        self.ledger.accepted(key, None)?;
        *req.context
            .attempt
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(native);
        let task = req.agent.prompt_turn(crate::agent::core::TurnInput {
            canonical_parts: req.context.user_parts.clone(),
            model_parts: Some(model_parts),
            ephemeral_prefixes: prefixes,
            run_context: Some(req.run.clone()),
            context: Some(req.context.clone()),
            turn: Some(&local),
        });
        tokio::pin!(task);
        let mut watch_error = None;
        let mut clock = tokio::time::interval(std::time::Duration::from_millis(100));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let result = loop {
            tokio::select! {
                out=&mut task=>break out,
                _=clock.tick()=>{
                    match self.should_stop(req,key){
                        Ok(true)=>local.abort(),
                        Err(error)=>{local.abort();watch_error=Some(error);}
                        Ok(false)=>{}
                    }
                }
            }
        };
        *req.context
            .attempt
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(error) = watch_error {
            return Err(error);
        }
        let (mut phase, error) = match result {
            Ok(()) => (AttemptPhase::Settled, None),
            Err(e) if local.is_aborted() => (AttemptPhase::Cancelled, Some(format!("cancelled: {e}"))),
            Err(e) => (AttemptPhase::Failed, Some(e.to_string())),
        };
        let mut report = AttemptReport { projection: Some("builtin".into()), error, ..Default::default() };
        if grant.unresolved(self, &self.ledger.attempt(key)?.context("missing attempt")?)? {
            phase = AttemptPhase::NeedsReconciliation;
            report.error = Some("model usage requires reconciliation".into());
        }
        if phase == AttemptPhase::Settled {
            let (turn, _) = req.context.projected_turn().await;
            if let Some(text) = turn
                .items
                .iter()
                .skip(previous_items)
                .rev()
                .filter(|i| i.status == crate::runtime::conversation::ConversationStatus::Completed)
                .find_map(|i| match &i.content {
                    crate::runtime::conversation::ConversationItemContent::AssistantMessage { text }
                        if !text.is_empty() =>
                    {
                        Some(text)
                    }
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
}
