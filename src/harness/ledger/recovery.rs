use super::*;
use crate::agent::{core::AgentTurn, types::AgentEvent};
use crate::harness::round::Rounds;
use crate::runtime::context::{ContextCoordinator, ContextTurn};
use crate::runtime::conversation::{ConversationDisposition, ConversationTurnRecord};
use crate::runtime::run::{RunEngine, RunStatus};
use crate::tools::types::ToolOutcome;
use mmdb::context::{HistoryKind, MessageStatus, RecordPin};

/// The turn a live attempt runs in: its projection is written through the
/// turn's own record of it, and published to whoever watches the turn.
pub(crate) struct LiveTurn<'a> {
    pub context: &'a ContextTurn,
    pub turn: &'a AgentTurn,
}

/// What the attempt ledger has decided about a run's harness outcome.
pub(crate) enum RunAttempt {
    /// The run never went through the harness.
    None,
    /// Its current attempt awaits reconciliation or a handoff; whoever resolves
    /// it projects the outcome and ends the run's turn.
    Undecided,
    /// Its current attempt is decided, but the harness still owes the run
    /// its outcome (`owed_projection`): the projection retry projects it and
    /// ends the run's turn. `answer` is the assistant message an answer
    /// projection writes into the turn (a builtin's terminal event writes
    /// none): a projection cut off may have left it started, and only the
    /// projection ends it, finished or, once given up, interrupted.
    Unprojected { answer: Option<String> },
    /// Its current attempt ended with this outcome, at this time.
    Decided { status: RunStatus, error: Option<String>, ended_at_ts: u64 },
}

/// How one action an attempt awaits ended, as learned after the fact by
/// someone other than its owner (`AttemptLedger::reconcile_from_ends`): the
/// action, and the result its turn records for it when the action is a call
/// of the attempt's turn.
pub(crate) struct ActionEnd {
    pub action: String,
    pub call: Option<CallResult>,
}

/// The result a call of a turn ends with
/// (`ContextCoordinator::record_call_result`).
pub(crate) struct CallResult {
    pub outcome: ToolOutcome,
    pub result: String,
    pub error: Option<String>,
}

/// The turn an outcome was to be projected into was withdrawn (undone): the
/// outcome can never be shown there.
#[derive(Debug, thiserror::Error)]
#[error("original turn withdrawn")]
pub(crate) struct TurnWithdrawn;

impl AttemptLedger {
    pub(crate) fn run_attempt(&self, run_id: &str) -> Result<RunAttempt> {
        Ok(match self.current(run_id)? {
            None => RunAttempt::None,
            Some(a) if !a.phase.is_terminal() || a.handoff.is_some() => RunAttempt::Undecided,
            Some(a) if self.owes_projection(&a)? => RunAttempt::Unprojected {
                answer: a
                    .report
                    .as_ref()
                    .is_some_and(|r| r.projection == Some(OutcomeProjection::Answer))
                    .then(|| answer_message(&a.key)),
            },
            Some(a) => RunAttempt::Decided {
                status: run_status(a.phase)?,
                error: a.report.as_ref().and_then(|r| r.error.clone()),
                ended_at_ts: terminal_ts(&a),
            },
        })
    }

    /// The run's current attempt `key` while it is decided and the harness
    /// ends its run; `None` while it is undecided, after a later attempt
    /// took its run, or when it is bound to a round, whose owner ends it.
    pub(crate) fn decided_for_harness(&self, key: &AttemptKey) -> Result<Option<AttemptRecord>> {
        Ok(self
            .current(&key.run_id)?
            .filter(|a| a.key == *key && a.phase.is_terminal() && a.handoff.is_none() && a.work.is_none()))
    }

    /// `decided_for_harness`, while the harness still owes the run its
    /// outcome; `None` once that projection was acknowledged (a later
    /// attempt's dispatch also drops it).
    pub(crate) fn owed_projection(&self, key: &AttemptKey) -> Result<Option<AttemptRecord>> {
        let Some(attempt) = self.decided_for_harness(key)? else { return Ok(None) };
        Ok(self.owes_projection(&attempt)?.then_some(attempt))
    }

    /// Whether the decided attempt `a`'s projection is pending and the
    /// harness's to make: a round's owner acknowledges its round's projections
    /// itself (`replay_one` leaves them pending for it).
    fn owes_projection(&self, a: &AttemptRecord) -> Result<bool> {
        Ok(a.work.is_none() && self.state.get(NS, format!("projection/{}", a.key.attempt_id))?.is_some())
    }

    /// Legacy cleanup defers both uncertain attempts and terminal facts whose
    /// host projection is still pending. An old run without a head is untouched.
    pub(crate) fn preserve_run(state: &StateStore, id: &str) -> Result<bool> {
        let Some((head, _)) = get::<StoredRunHead>(state, &head_key(id))? else {
            return Ok(false);
        };
        ensure!(head.schema_version == VERSION && head.run_id == id, "unsupported harness run");
        let Some(ref k) = head.current_key else {
            return Ok(false);
        };
        let Some((a, _)) = get::<AttemptRecord>(state, &attempt_key(k))? else {
            return Ok(false);
        };
        Ok(!a.phase.is_terminal() || state.get(NS, format!("projection/{}", a.key.attempt_id))?.is_some())
    }

    fn index<T: DeserializeOwned>(&self, prefix: &str) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let page = self.state.scan_page_after(NS, prefix, after.as_deref(), 64, 256)?;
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
            .index::<Lease>("open/")?
            .into_iter()
            .map(|lease| {
                let record = self.attempt(&lease.key)?.context("unresolved attempt missing")?;
                ensure!(!record.phase.is_terminal() || record.handoff.is_some(), "invalid unresolved attempt index");
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(active.into_iter().filter(|a| !a.phase.is_terminal()).collect())
    }

    /// Startup reconciliation of attempts the previous daemon left open, by
    /// the restart policy each was dispatched with.
    ///
    /// An attempt that ran inside the daemon (`RestartPolicy::in_process`) has
    /// nothing of it still running after a restart: unless a tool effect intent has
    /// no receipt (`pending_actions`), it ends `Interrupted` and releases its session
    /// and workspace leases. An attempt outside the daemon whose driver can
    /// tell what became of it (`observable`) awaits reconciliation, and
    /// `restore` asks its driver; what the driver cannot tell ends as below
    /// (`AttemptCoordinator::observe`). One whose driver cannot tell ends
    /// `Interrupted` if it ran in plan (`ReadOnly`), and otherwise awaits
    /// reconciliation: what it changed is known only to the owner.
    pub fn recover(&self) -> Result<Vec<AttemptRecord>> {
        self.unresolved()?
            .into_iter()
            .map(|a| {
                let policy = a.scope.restart;
                let effect_in_doubt = !a.pending_actions.is_empty()
                    || !policy.in_process && (policy.observable || policy.effects == AttemptEffects::MayWrite);
                if effect_in_doubt && a.phase == AttemptPhase::NeedsReconciliation {
                    return Ok(a);
                }
                let (phase, error) = if effect_in_doubt {
                    (AttemptPhase::NeedsReconciliation, "daemon restarted after dispatch intent")
                } else {
                    (AttemptPhase::Interrupted, "interrupted by daemon restart")
                };
                // Cut off in dispatch, an attempt in the daemon never began,
                // and one left for the owner says so until reconciled; one
                // outside the daemon ended here may have begun all the same
                // (its process may have taken the prompt), so it is not
                // marked: what it spent stays unknown.
                let not_started = a.phase == AttemptPhase::Dispatching && (policy.in_process || effect_in_doubt);
                self.finish(
                    &a.key,
                    phase,
                    AttemptReport {
                        error: Some(error.into()),
                        previous_phase: Some(a.phase),
                        not_started,
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    /// The reconciliation that ends the attempt `a` `Interrupted`, by `actor`
    /// on `evidence`, once someone other than its owner learned how each
    /// action it awaits ended (`ends`, one per pending action; none when it
    /// awaits none). Each end's call result goes into the attempt's turn
    /// first, a result the call already has staying: decided first, a start
    /// cut off in between would leave the open-turn walk to stamp the calls
    /// EffectUnknown. The command is returned for the caller to send, by
    /// whichever path projects the decision for it. Its id is one per actor,
    /// attempt and control revision, so the same reconciliation made again
    /// is the same command, and its evidence is cut to what the ledger
    /// keeps. Errs and writes nothing while `a` awaits no reconciliation or
    /// a handoff, or when `ends` do not name exactly the actions it awaits.
    pub(crate) async fn reconcile_from_ends(
        &self,
        context: &ContextCoordinator,
        a: &AttemptRecord,
        ends: Vec<ActionEnd>,
        evidence: String,
        actor: &str,
    ) -> Result<ControlCommand> {
        ensure!(
            a.phase == AttemptPhase::NeedsReconciliation && a.handoff.is_none(),
            "the attempt awaits no reconciliation"
        );
        let ended: BTreeSet<&str> = ends.iter().map(|end| end.action.as_str()).collect();
        let awaited: BTreeSet<&str> = a.pending_actions.iter().map(String::as_str).collect();
        ensure!(
            ended.len() == ends.len() && ended == awaited,
            "the ends do not name exactly the actions the attempt awaits"
        );
        let evidence = bounded_evidence(evidence);
        ensure!(!evidence.trim().is_empty(), "missing reconciliation evidence");
        let command = ControlCommand {
            command_id: format!("{actor}-{}-{}", a.key.attempt_id, a.control_revision),
            control_revision: a.control_revision,
            action: ControlAction::Reconcile { outcome: AttemptPhase::Interrupted, evidence, actor: actor.into() },
        };
        bounded_id(actor)?;
        bounded_id(&command.command_id)?;
        for end in ends {
            if let Some(call) = end.call {
                context.record_call_result(&a.session_id, &a.key.run_id, &end.action, call.outcome, call.result, call.error).await?;
            }
        }
        Ok(command)
    }

    /// Drops what the ledger keeps of a purged session's content: the answer
    /// texts of its attempts, the projections still to replay into it, its
    /// last-success pointer and what the owner accepted for the rest of it.
    /// Attempt records stay; the session is marked forgotten
    /// (`forgotten/{hash}`). Blobs are shared by digest: one that an attempt
    /// of a session not yet forgotten names is kept until that session is
    /// forgotten too, whichever goes first. The mark is committed before the
    /// answers are judged, so of two sessions forgotten at once, the one
    /// judged last sees the other's mark and deletes the blob they share.
    /// Repeating it finishes a forget cut short, then does nothing.
    pub fn forget_session(&self, session: &str) -> Result<()> {
        let mark = format!("forgotten/{}", hash(session));
        if self.state.get(NS, &mark)?.is_none() {
            let put = StateMutation::Put { key: mark.into_bytes(), value: json!(session), expected_revision: None };
            self.state.apply(NS, vec![put])?;
        }
        let forgotten: BTreeSet<String> = self.index("forgotten/")?.into_iter().collect();
        let attempts: Vec<AttemptRecord> = self.index("attempt/")?;
        let still_named: BTreeSet<&str> = attempts
            .iter()
            .filter(|a| !forgotten.contains(&a.session_id))
            .flat_map(|a| a.artifacts.iter().map(|f| f.digest.as_str()))
            .collect();
        let purged: Vec<&AttemptRecord> = attempts.iter().filter(|a| a.session_id == session).collect();
        let mut names: BTreeSet<String> = purged
            .iter()
            .flat_map(|a| a.artifacts.iter())
            .filter(|f| f.id == "answer" && !still_named.contains(f.digest.as_str()))
            .map(|f| format!("blob/{}", f.digest))
            .collect();
        names.extend(purged.iter().map(|a| format!("projection/{}", a.key.attempt_id)));
        names.insert(format!("last_success/{}", hash(session)));
        let mut after = None;
        loop {
            let page = self.state.scan_page_after(NS, &session_grants(session), after.as_deref(), 64, 256)?;
            names.extend(page.entries.into_iter().map(|entry| String::from_utf8_lossy(&entry.key).into_owned()));
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        let mut deletes = Vec::new();
        for name in names {
            if self.state.get(NS, &name)?.is_some() {
                deletes.push(NamespacedStateMutation::new(NS, StateMutation::Delete { key: name.into_bytes(), expected_revision: None }));
            }
        }
        if !deletes.is_empty() {
            self.state.apply_namespaced(deletes)?;
        }
        Ok(())
    }

    pub fn pending_projections(&self) -> Result<Vec<AttemptRecord>> {
        self.index::<PendingProjection>("projection/")?
            .into_iter()
            .map(|pending| {
                let a = self.attempt(&pending.key)?.context("projection attempt missing")?;
                ensure!(a.phase.is_terminal(), "nonterminal projection receipt");
                Ok(a)
            })
            .collect()
    }

    pub fn ack_projection(&self, key: &AttemptKey) -> Result<()> {
        ensure!(
            !self.current(&key.run_id)?.is_some_and(|a| a.key == *key && a.handoff.is_some()),
            "handoff pending"
        );
        let name = format!("projection/{}", key.attempt_id);
        // A conflict is another acknowledgement, or a failed try noted meanwhile.
        for _ in 0..32 {
            let Some((pending, revision)) = get::<PendingProjection>(&self.state, &name)? else {
                self.state.confirm_durable()?;
                return Ok(());
            };
            ensure!(pending.key == *key, "wrong projection owner");
            let delete = StateMutation::Delete { key: name.clone().into_bytes(), expected_revision: Some(revision) };
            match self.state.apply(NS, vec![delete]) {
                Ok(()) => return Ok(()),
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        bail!("projection acknowledgement keeps conflicting")
    }

    /// Notes that a try to make the projection of the decided attempt `key`
    /// failed, and returns how many tries of it failed in all, across starts:
    /// the projection retry gives up after a bounded number, however often
    /// the daemon restarts. `None` once nothing is to be projected any more
    /// (acknowledged, or dropped by a later attempt's dispatch).
    pub(crate) fn projection_failed(&self, key: &AttemptKey) -> Result<Option<u32>> {
        let name = format!("projection/{}", key.attempt_id);
        for _ in 0..32 {
            let Some((mut pending, revision)) = get::<PendingProjection>(&self.state, &name)? else { return Ok(None) };
            ensure!(pending.key == *key, "wrong projection owner");
            pending.failed = pending.failed.saturating_add(1);
            let noted = StateMutation::Put {
                key: name.clone().into_bytes(),
                value: serde_json::to_value(&pending)?,
                expected_revision: Some(revision),
            };
            match self.state.apply(NS, vec![noted]) {
                Ok(()) => return Ok(Some(pending.failed)),
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        bail!("noting a failed projection keeps conflicting")
    }

    /// How many tries to make the projection of the decided attempt `key`
    /// failed so far, across starts (`projection_failed`); `None` once
    /// nothing is to be projected any more.
    pub(crate) fn projection_failures(&self, key: &AttemptKey) -> Result<Option<u32>> {
        let name = format!("projection/{}", key.attempt_id);
        let Some((pending, _)) = get::<PendingProjection>(&self.state, &name)? else { return Ok(None) };
        ensure!(pending.key == *key, "wrong projection owner");
        Ok(Some(pending.failed))
    }

    /// Projects a decided attempt's outcome into its run's open turn, by the
    /// projection its report names: a builtin's terminal event, or the answer
    /// and its terminal notice. The same for a live attempt and a replay; a
    /// live attempt's projection also reaches its turn's watchers. The turn
    /// stays open, and the answer's turn record is returned.
    pub(crate) async fn project(
        &self,
        ctx: &ContextCoordinator,
        run: &RunContext,
        a: &AttemptRecord,
        live: Option<LiveTurn<'_>>,
    ) -> Result<Option<ConversationTurnRecord>> {
        let report = a.report.as_ref().context("missing outcome")?;
        match report.projection {
            Some(OutcomeProjection::Live) => {
                let Some(event) = &report.terminal else { return Ok(None) };
                ensure!(matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. }), "invalid native terminal event");
                match live {
                    Some(live) => {
                        live.context.emit(event.clone()).await?;
                        live.turn.publish(event.clone());
                    }
                    None => {
                        ctx.append(run, format!("{}:terminal", run.run_id), HistoryKind::Notice, serde_json::to_value(event)?).await?;
                    }
                }
                Ok(None)
            }
            Some(OutcomeProjection::Answer) => self.project_answer(ctx, run, a, live.map(|l| l.turn)).await.map(Some),
            None => Ok(None),
        }
    }

    async fn project_answer(
        &self,
        ctx: &ContextCoordinator,
        run: &RunContext,
        a: &AttemptRecord,
        watchers: Option<&AgentTurn>,
    ) -> Result<ConversationTurnRecord> {
        let key = &a.key;
        ensure!(
            key.run_id == run.run_id
                && a.handoff.is_none()
                && a.session_id == run.session_id
                && self.current(&key.run_id)?.is_some_and(|v| {
                    v.key == *key && v.phase == a.phase && v.handoff.is_none() && v.phase.is_terminal()
                }),
            "uncommitted attempt projection"
        );
        let prior = ctx.runtime.get_conversation_turn(&run.session_id, &run.run_id).await?.context("original turn is unavailable")?;
        if prior.disposition != ConversationDisposition::Visible {
            return Err(TurnWithdrawn.into());
        }
        let report = a.report.as_ref().context("terminal report missing")?;
        let sources = answer_sources(a, &prior);
        let prefix = format!("{}:harness:{}", key.run_id, key.attempt_id);
        let reply = if let Some(pin) = &report.artifact {
            ensure!(pin.key == *key, "report references a different attempt");
            Some(self.read_artifact(pin)?)
        } else {
            report.answer.clone()
        };
        if let Some(answer) = &reply {
            let msg_id = answer_message(key);
            write_answer_body(ctx, run, &msg_id, answer, &sources).await?;
            ctx.append_with_sources(
                run,
                format!("{msg_id}:terminal"),
                HistoryKind::AssistantTerminal { message_id: msg_id, status: MessageStatus::Completed },
                json!({ "message": miumiu_contracts::model::ModelMessage::assistant(answer.clone()) }),
                sources.clone(),
            )
            .await?;
        }
        let event = if a.phase == AttemptPhase::Settled {
            AgentEvent::Done { stop_reason: crate::llm::types::StopReason::Stop, usage: report.usage.clone() }
        } else {
            AgentEvent::Error { message: report.error.clone().unwrap_or_else(|| "execution stopped".into()) }
        };
        ctx.append_with_sources(run, format!("{prefix}:terminal"), HistoryKind::Notice, serde_json::to_value(&event)?, sources)
            .await?;
        if let Some(turn) = watchers {
            if let Some(answer) = reply {
                turn.publish(AgentEvent::TextDelta { delta: answer });
            }
            turn.publish(event);
        }
        // The turn is still open; whoever closes it gives it its final status.
        ctx.runtime.get_conversation_turn(&run.session_id, &run.run_id).await?.context("turn projection missing")
    }

    /// Brings the decided attempt `key`'s outcome into its run and ends the
    /// run's turn: replays a projection still pending and hands a round's
    /// attempt to its owner, then closes the turn. The close follows the
    /// acknowledgement, so an attempt whose projection is already
    /// acknowledged may still have its turn open (a close that failed after
    /// it): that turn closes now too.
    pub(crate) async fn project_control(
        &self,
        runs: &RunEngine,
        context: &ContextCoordinator,
        rounds: Option<&dyn Rounds>,
        key: &AttemptKey,
    ) -> Result<()> {
        let current = self.current(&key.run_id)?.context("attempt missing")?;
        ensure!(current.key == *key && current.phase.is_terminal(), "attempt is not settled");
        if self.state.get(NS, format!("projection/{}", key.attempt_id))?.is_some() {
            self.replay_one(runs, context, &current).await?;
            if current.work.is_some() {
                rounds.context("Work owner unavailable; projection remains pending")?.reconcile(self, &current).await?;
            }
        }
        context.close_ended_turn(&current.session_id, &key.run_id).await?;
        Ok(())
    }

    /// Ends the run of the decided attempt `a`, whose outcome can never be
    /// projected into its turn, for `reason`: a notice in the turn says the
    /// answer cannot be shown and why, the run record fails with that, the
    /// projection is acknowledged, and the turn closes failed. The run record
    /// fails before the acknowledgement: a crash in between leaves the
    /// projection pending, so the next start tries the attempt again, where
    /// acknowledging first would let its walk close the turn with the
    /// attempt's own outcome. That start may give the run up for another
    /// reason (the last error's text differs): the turn keeps the first
    /// notice, and the run record takes the last reason. A run without a
    /// turn takes neither the notice nor a close.
    ///
    /// A turn that already closed shows how its run ended: its close came
    /// after the run record took the outcome, and only the acknowledgement
    /// failed. Its run is not failed then; the projection is finished as a
    /// replay finishes one (`replay_one`), the run record keeping the
    /// attempt's own outcome. Returns whether the run was given up, which
    /// it is not then.
    pub(crate) async fn abandon_projection(
        &self,
        runs: &RunEngine,
        ctx: &ContextCoordinator,
        a: &AttemptRecord,
        reason: &str,
    ) -> Result<bool> {
        let key = &a.key;
        let message = format!("the answer could not be shown: {reason}");
        let record = runs.get_run(&key.run_id)?;
        let open = match ctx.turn_state(&a.session_id, &key.run_id).await? {
            Some(mmdb::context::TurnState::Open(_)) => true,
            None => false,
            Some(mmdb::context::TurnState::Closed(_)) => {
                match record {
                    Some(_) => self.replay_one(runs, ctx, a).await?,
                    None => self.ack_projection(key)?,
                }
                return Ok(false);
            }
        };
        if open {
            let mut run = match &record {
                Some(record) => record.context(),
                None => RunContext::external(&a.session_id, &key.run_id, &crate::features::FeatureSnapshot::default()),
            };
            run.session_id = a.session_id.clone();
            // The startup walk left the answer's message to this projection.
            ctx.interrupt_message(&run, &answer_message(key), "the answer could not be shown").await?;
            let notice = AgentEvent::Error { message: message.clone() };
            ctx.append_first(&run, unprojectable_notice(key), HistoryKind::Notice, serde_json::to_value(&notice)?).await?;
        }
        if record.is_some() {
            runs.project_harness_outcome(&key.run_id, RunStatus::Failed, terminal_ts(a), Some(&message)).await?;
        }
        self.ack_projection(key)?;
        if open {
            ctx.close_ended_turn(&a.session_id, &key.run_id).await?;
        }
        Ok(true)
    }

    /// Startup: replays every pending projection but a handoff's. One that
    /// fails stays pending, its failed try noted, for the projection retry.
    pub(crate) async fn replay_projections(&self, runs: &RunEngine, ctx: &ContextCoordinator) -> Result<()> {
        for a in self.pending_projections()? {
            if a.handoff.is_some() {
                continue;
            }
            if let Err(error) = self.replay_one(runs, ctx, &a).await {
                tracing::warn!(attempt_id=%a.key.attempt_id, error=%error, "harness projection remains pending");
                // Each start's try counts, so a projection that fails at every
                // start is still given up, however short each process lives.
                if let Err(error) = self.projection_failed(&a.key) {
                    tracing::warn!(attempt_id=%a.key.attempt_id, %error, "could not note a failed harness projection");
                }
            }
        }
        Ok(())
    }

    /// Projects a settled attempt into the run's history and records. It leaves
    /// the run's turn open: at startup, interrupted messages and calls are settled
    /// after the replay and the turn closes after them
    /// (`ContextCoordinator::recover_interrupted`); a reconciliation, an
    /// observation and the projection retry close it in
    /// [`Self::project_control`]. A replay that fails leaves the projection
    /// pending and the turn open for the projection retry, unless the attempt
    /// is bound to a round, whose owner takes it. A turn that has already
    /// ended takes no more records (a restart closed a round's turn with this
    /// attempt's decided outcome, say), so a later replay projects only the
    /// run record.
    pub(crate) async fn replay_one(
        &self,
        runs: &RunEngine,
        ctx: &ContextCoordinator,
        a: &AttemptRecord,
    ) -> Result<()> {
        let key = &a.key;
        ensure!(a.handoff.is_none(), "handoff pending");
        ensure!(
            self.current(&key.run_id)?.is_some_and(|v| v.key == *key && v.phase == a.phase),
            "stale projection"
        );
        let record = runs.get_run(&key.run_id)?.context("harness run record missing")?;
        let run = record.context();
        let report = a.report.as_ref().context("missing outcome")?;
        let open = matches!(ctx.turn_state(&run.session_id, &run.run_id).await?, Some(mmdb::context::TurnState::Open(_)));
        if open {
            self.project(ctx, &run, a, None).await?;
        } else {
            tracing::info!(run_id = %run.run_id, "turn already ended; projecting the harness outcome into the run record only");
        }
        runs.project_harness_outcome(&run.run_id, run_status(a.phase)?, terminal_ts(a), report.error.as_deref()).await?;
        if run.work.is_none() {
            self.ack_projection(key)?;
        }
        Ok(())
    }
}

/// The assistant message the answer projection of attempt `key` writes into
/// its run's turn.
fn answer_message(key: &AttemptKey) -> String {
    format!("{}:harness:{}:assistant", key.run_id, key.attempt_id)
}

/// The event id of the notice that the outcome of attempt `key` cannot be
/// shown.
fn unprojectable_notice(key: &AttemptKey) -> String {
    format!("{}:harness:{}:unprojectable", key.run_id, key.attempt_id)
}

/// The records an answer projection of `a` cites: the attempt's sources and
/// the record that opened its turn (`prior`).
fn answer_sources(a: &AttemptRecord, prior: &ConversationTurnRecord) -> Vec<RecordPin> {
    let mut sources: Vec<RecordPin> = a.scope.sources.clone();
    if let Some(pin) = prior.items.first().and_then(|item| item.source.clone()) {
        if !sources.contains(&pin) {
            sources.push(pin);
        }
    }
    sources
}

/// Writes the answer message `msg_id` of `run`'s turn up to its terminal:
/// its start, then `answer` in fragments of at most 16 KiB.
async fn write_answer_body(
    ctx: &ContextCoordinator,
    run: &RunContext,
    msg_id: &str,
    answer: &str,
    sources: &[RecordPin],
) -> Result<()> {
    ctx.append_with_sources(
        run,
        format!("{msg_id}:start"),
        HistoryKind::AssistantStarted { message_id: msg_id.to_owned() },
        serde_json::to_value(AgentEvent::TurnStart { turn: 1 })?,
        sources.to_vec(),
    )
    .await?;
    let (mut start, mut ordinal) = (0, 0);
    while start < answer.len() {
        let mut end = (start + 16 * 1024).min(answer.len());
        while !answer.is_char_boundary(end) {
            end -= 1;
        }
        ctx.append_with_sources(
            run,
            format!("{msg_id}:fragment:{ordinal}"),
            HistoryKind::AssistantFragment { message_id: msg_id.to_owned(), ordinal },
            serde_json::to_value(AgentEvent::TextDelta { delta: answer[start..end].into() })?,
            sources.to_vec(),
        )
        .await?;
        start = end;
        ordinal += 1;
    }
    Ok(())
}

#[cfg(test)]
impl AttemptLedger {
    /// Writes what the answer projection of the decided attempt `a` writes
    /// into its run's turn before the answer's terminal, as a projection cut
    /// off there leaves it: the message started, all of `answer` in it, and
    /// no terminal.
    pub(crate) async fn plant_cut_off_answer(&self, ctx: &ContextCoordinator, run: &RunContext, a: &AttemptRecord, answer: &str) -> Result<()> {
        let prior = ctx.runtime.get_conversation_turn(&run.session_id, &run.run_id).await?.context("original turn is unavailable")?;
        write_answer_body(ctx, run, &answer_message(&a.key), answer, &answer_sources(a, &prior)).await
    }

    /// Writes the notice that the answer of the decided attempt `a` cannot be
    /// shown, for `reason`, as a run given up whose wrap-up was cut off after
    /// its notice leaves it.
    pub(crate) async fn plant_unprojectable_notice(&self, ctx: &ContextCoordinator, run: &RunContext, a: &AttemptRecord, reason: &str) -> Result<()> {
        let notice = AgentEvent::Error { message: format!("the answer could not be shown: {reason}") };
        ctx.append(run, unprojectable_notice(&a.key), HistoryKind::Notice, serde_json::to_value(&notice)?).await?;
        Ok(())
    }
}

fn run_status(phase: AttemptPhase) -> Result<RunStatus> {
    match phase {
        AttemptPhase::Settled => Ok(RunStatus::Completed),
        AttemptPhase::Failed => Ok(RunStatus::Failed),
        AttemptPhase::Cancelled => Ok(RunStatus::Cancelled),
        AttemptPhase::Interrupted => Ok(RunStatus::Interrupted),
        _ => bail!("unsettled attempt"),
    }
}

fn terminal_ts(a: &AttemptRecord) -> u64 {
    a.updated_at_ms.max(0) as u64
}
