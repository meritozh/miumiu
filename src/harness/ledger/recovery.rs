use super::*;
use crate::agent::types::AgentEvent;
use crate::runtime::context::ContextCoordinator;
use crate::runtime::conversation::{
    ConversationDisposition, ConversationStatus, ConversationTurnRecord,
};
use crate::runtime::run::{RunEngine, RunRecord, RunStatus};
use crate::runtime::store::RuntimeStore;
use mmdb::context::{HistoryKind, MessageStatus, RecordPin};

impl AttemptLedger {
    /// Legacy cleanup defers both uncertain attempts and terminal facts whose
    /// host projection is still pending. An old run without a head is untouched.
    pub(crate) fn preserve_run(state: &StateStore, id: &str) -> Result<bool> {
        let Some((head, _)) = get::<RunSnapshot>(state, &head_key(id))? else {
            return Ok(false);
        };
        ensure!(
            head.schema_version == VERSION && head.run_id == id,
            "unsupported harness run"
        );
        let Some(a) = head.current else {
            return Ok(false);
        };
        Ok(!a.phase.is_terminal()
            || state
                .get(NS, format!("projection/{}", a.key.attempt_id))?
                .is_some())
    }

    fn index<T: DeserializeOwned>(&self, prefix: &str) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .state
                .scan_page_after(NS, prefix, after.as_deref(), 64, 256)?;
            for entry in page.entries {
                rows.push(serde_json::from_value(entry.value)?);
            }
            after = page.next_after;
            if after.is_none() {
                return Ok(rows);
            }
        }
    }

    pub fn unresolved(&self) -> Result<Vec<AttemptRecord>> {
        let active = self
            .index::<super::leases::Lease>("open/")?
            .into_iter()
            .map(|lease| {
                let key = lease.key;
                let record = self.attempt(&key)?.context("unresolved attempt missing")?;
                ensure!(
                    !record.phase.is_terminal() || record.handoff.is_some(),
                    "invalid unresolved attempt index"
                );
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(active
            .into_iter()
            .filter(|a| !a.phase.is_terminal())
            .collect())
    }

    /// Runs before legacy Run/Work cleanup and before dispatch admission.
    /// No crash window with committed dispatch intent is evidence of non-delivery.
    pub fn recover(&self) -> Result<Vec<AttemptRecord>> {
        self.unresolved()?.into_iter().map(|a|{
            if a.phase==AttemptPhase::NeedsReconciliation {return Ok(a);}
            self.finish(&a.key,AttemptPhase::NeedsReconciliation,json!({"error":"daemon restarted after dispatch intent","previous_phase":a.phase}))
        }).collect()
    }

    pub fn acknowledged_reconnect(
        &self,
        key: &AttemptKey,
        native: &Value,
    ) -> Result<AttemptRecord> {
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            ensure!(
                !native.is_null() && a.native.as_ref() == Some(native),
                "unverified native locator"
            );
            if matches!(a.phase, AttemptPhase::Running | AttemptPhase::Stopping) {
                return Ok(a.clone());
            }
            ensure!(
                a.phase == AttemptPhase::NeedsReconciliation,
                "attempt is no longer reconnectable"
            );
            // Re-observing the original execution does not reopen the action
            // gate following a cancel or a handoff request.
            let stopped = a
                .report
                .as_ref()
                .and_then(|r| r.get("previous_phase"))
                .is_some_and(|p| p == "stopping")
                || a.handoff.is_some()
                || a.stop_requested;
            a.phase = if stopped {
                AttemptPhase::Stopping
            } else {
                AttemptPhase::Running
            };
            tx.save_attempt()?;
            tx.event(Some(key), "reconnected", None, Value::Null)?;
            Ok(tx.current(key)?.clone())
        })
    }

    pub fn pending_projections(&self) -> Result<Vec<AttemptRecord>> {
        self.index::<(AttemptKey, u64)>("projection/")?
            .into_iter()
            .map(|(key, _)| {
                let a = self.attempt(&key)?.context("projection attempt missing")?;
                ensure!(a.phase.is_terminal(), "nonterminal projection receipt");
                Ok(a)
            })
            .collect()
    }

    pub fn ack_projection(&self, key: &AttemptKey) -> Result<()> {
        ensure!(
            !self
                .current(&key.run_id)?
                .is_some_and(|a| a.key == *key && a.handoff.is_some()),
            "handoff pending"
        );
        let name = format!("projection/{}", key.attempt_id);
        let Some(((expected, _cursor), revision)) = get::<(AttemptKey, u64)>(&self.state, &name)?
        else {
            self.state.confirm_durable()?;
            return Ok(());
        };
        ensure!(expected == *key, "wrong projection owner");
        match self.state.apply(
            NS,
            vec![StateMutation::Delete {
                key: name.into_bytes(),
                expected_revision: Some(revision),
            }],
        ) {
            Ok(()) => Ok(()),
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => {
                self.state.confirm_durable()?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Project only a fenced, committed external result. Every native event
    /// identifier is derived from the immutable attempt, so recovery can
    /// repeat this after any of the individual cross-store commits.
    pub(crate) async fn project_external(
        &self,
        ctx: &ContextCoordinator,
        run: &RunContext,
        a: &AttemptRecord,
    ) -> Result<ConversationTurnRecord> {
        let key = &a.key;
        ensure!(
            key.run_id == run.run_id
                && a.handoff.is_none()
                && a.session_id == run.thread_id
                && self.current(&key.run_id)?.is_some_and(|v| v.key == *key
                    && v.phase == a.phase
                    && v.handoff.is_none()
                    && v.phase.is_terminal()),
            "uncommitted attempt projection"
        );
        let prior = ctx
            .runtime
            .get_conversation_turn(&run.thread_id, &run.run_id)
            .await?
            .context("original turn is unavailable")?;
        ensure!(
            prior.disposition == ConversationDisposition::Visible,
            "original turn withdrawn"
        );
        let report = a.report.as_ref().context("terminal report missing")?;
        let mut sources: Vec<RecordPin> = match a.scope.get("sources") {
            Some(v) => serde_json::from_value(v.clone())?,
            None => Vec::new(),
        };
        if let Some(pin) = prior.items.first().and_then(|item| item.source.clone()) {
            if !sources.contains(&pin) {
                sources.push(pin);
            }
        }
        let prefix = format!("{}:harness:{}", key.run_id, key.attempt_id);
        let reply = if let Some(value) = report.get("artifact").filter(|v| !v.is_null()) {
            let pin: ArtifactRef = serde_json::from_value(value.clone())?;
            ensure!(pin.key == *key, "report references a different attempt");
            Some(self.read_artifact(&pin)?)
        } else {
            report
                .get("answer")
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        if let Some(answer) = reply {
            let msg_id = format!("{prefix}:assistant");
            ctx.append_with_sources(
                run,
                format!("{msg_id}:start"),
                HistoryKind::AssistantStarted {
                    message_id: msg_id.clone(),
                },
                serde_json::to_value(AgentEvent::TurnStart { turn: 1 })?,
                sources.clone(),
            )
            .await?;
            // Native UI projections read bounded records. Preserve UTF-8
            // boundaries and deterministic fragment ordinals for long reports.
            let mut start = 0;
            let mut ordinal = 0;
            while start < answer.len() {
                let mut end = (start + 16 * 1024).min(answer.len());
                while !answer.is_char_boundary(end) {
                    end -= 1;
                }
                ctx.append_with_sources(
                    run,
                    format!("{msg_id}:fragment:{ordinal}"),
                    HistoryKind::AssistantFragment {
                        message_id: msg_id.clone(),
                        ordinal,
                    },
                    serde_json::to_value(AgentEvent::TextDelta {
                        delta: answer[start..end].into(),
                    })?,
                    sources.clone(),
                )
                .await?;
                start = end;
                ordinal += 1;
            }
            ctx.append_with_sources(
                run,
                format!("{msg_id}:terminal"),
                HistoryKind::AssistantTerminal {
                    message_id: msg_id,
                    status: MessageStatus::Completed,
                },
                json!({"message":rig_core::completion::Message::assistant(answer)}),
                sources.clone(),
            )
            .await?;
        }
        let error = report.get("error").and_then(Value::as_str);
        let event = if a.phase == AttemptPhase::Settled {
            let usage = report
                .get("usage")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()?;
            AgentEvent::Done {
                stop_reason: crate::llm::types::StopReason::Stop,
                usage,
            }
        } else {
            AgentEvent::Error {
                message: error.unwrap_or("execution stopped").into(),
            }
        };
        ctx.append_with_sources(
            run,
            format!("{prefix}:terminal"),
            HistoryKind::Notice,
            serde_json::to_value(event)?,
            sources,
        )
        .await?;
        let mut turn = ctx
            .runtime
            .get_conversation_turn(&run.thread_id, &run.run_id)
            .await?
            .context("turn projection missing")?;
        finish_turn(&mut turn, a);
        Ok(turn)
    }

    pub(crate) async fn project_control(
        &self,
        store: &RuntimeStore,
        runs: &RunEngine,
        context: &ContextCoordinator,
        work_driver: Option<&crate::work::driver::WorkDriver>,
        key: &AttemptKey,
    ) -> Result<()> {
        let current = self.current(&key.run_id)?.context("attempt missing")?;
        ensure!(
            current.key == *key && current.phase.is_terminal(),
            "attempt is not settled"
        );
        if self
            .state
            .get(NS, format!("projection/{}", key.attempt_id))?
            .is_none()
        {
            return Ok(());
        }
        self.replay_one(store, runs, context, &current).await?;
        if current.work.is_some() {
            work_driver
                .context("Work owner unavailable; projection remains pending")?
                .reconcile_attempt(&current)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn replay_projections(
        &self,
        store: &RuntimeStore,
        runs: &RunEngine,
        ctx: &ContextCoordinator,
    ) -> Result<()> {
        for a in self.pending_projections()? {
            if a.handoff.is_some() {
                continue;
            }
            // Failure for one run must retain its exact outbox receipt without
            // preventing observation of unrelated sessions or works.
            if let Err(error) = self.replay_one(store, runs, ctx, &a).await {
                tracing::warn!(attempt_id=%a.key.attempt_id,error=%error,"harness projection remains pending");
            }
        }
        Ok(())
    }

    pub(crate) async fn replay_one(
        &self,
        store: &RuntimeStore,
        runs: &RunEngine,
        ctx: &ContextCoordinator,
        a: &AttemptRecord,
    ) -> Result<()> {
        let key = &a.key;
        ensure!(a.handoff.is_none(), "handoff pending");
        ensure!(
            self.current(&key.run_id)?
                .is_some_and(|v| v.key == *key && v.phase == a.phase),
            "stale projection"
        );
        let record = runs
            .get_run(&key.run_id)?
            .context("harness run record missing")?;
        let run = run_context(&record);
        let report = a.report.as_ref().context("missing outcome")?;
        let projection = report.get("projection").and_then(Value::as_str);
        if projection == Some("builtin") {
            // ContextTurn::emit writes this exact identifier, empty dependencies
            // and event payload. Appending again recovers its original receipt.
            if let Some(payload) = report.get("terminal").filter(|v| !v.is_null()) {
                let event: AgentEvent = serde_json::from_value(payload.clone())?;
                ensure!(
                    matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. }),
                    "invalid native terminal event"
                );
                ctx.append(
                    &run,
                    format!("{}:terminal", run.run_id),
                    HistoryKind::Notice,
                    payload.clone(),
                )
                .await?;
            }
        }
        let turn = if projection == Some("external") {
            Some(self.project_external(ctx, &run, a).await?)
        } else if let Some(mut turn) = store
            .cached_conversation_turn(&run.thread_id, &run.run_id)
            .await?
        {
            finish_turn(&mut turn, a);
            Some(turn)
        } else {
            None
        };
        if let Some(turn) = turn {
            store.cache_conversation_turn(&turn)?;
        }
        runs.project_harness_outcome(
            &run.run_id,
            run_status(a.phase)?,
            terminal_ts(a),
            report.get("error").and_then(Value::as_str),
        )
        .await?;
        // Work settlement must first revalidate its own report and bound inputs.
        if run.work.is_none() {
            self.ack_projection(key)?;
        }
        Ok(())
    }
}

fn run_context(record: &RunRecord) -> RunContext {
    RunContext {
        run_id: record.run_id.clone(),
        thread_id: record.thread_id.clone(),
        parent_run_id: record.parent_run_id.clone(),
        step_id: 0,
        profile_id: record.profile_id.clone(),
        profile_revision: record.profile_revision,
        feature_digest: record.feature_digest.clone(),
        attempt: record.attempt,
        kind: record.kind,
        work: record.work,
    }
}

fn run_status(phase: AttemptPhase) -> Result<RunStatus> {
    match phase {
        AttemptPhase::Settled => Ok(RunStatus::Completed),
        AttemptPhase::Failed => Ok(RunStatus::Failed),
        AttemptPhase::Cancelled => Ok(RunStatus::Cancelled),
        _ => bail!("unsettled attempt"),
    }
}

fn terminal_ts(a: &AttemptRecord) -> u64 {
    a.updated_at_ms.max(0) as u64
}

fn finish_turn(turn: &mut ConversationTurnRecord, a: &AttemptRecord) {
    let status = match a.phase {
        AttemptPhase::Settled => ConversationStatus::Completed,
        AttemptPhase::Cancelled => ConversationStatus::Cancelled,
        _ => ConversationStatus::Failed,
    };
    let at = terminal_ts(a);
    turn.status = status;
    turn.completed_at_ts = Some(at);
    turn.error = a
        .report
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    for item in &mut turn.items {
        if item.status == ConversationStatus::Running {
            item.status = status;
            item.completed_at_ts = Some(at);
            item.revision = item.revision.saturating_add(1);
        }
    }
}
