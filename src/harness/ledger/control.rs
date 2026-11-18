use super::*;

#[derive(Serialize, Deserialize)]
struct RecordedCommand {
    digest: String,
    receipt: ControlReceipt,
}

impl AttemptLedger {
    pub fn request_approval(
        &self,
        key: &AttemptKey,
        id: &str,
        digest: &str,
        description: &str,
        expires_at_ms: i64,
    ) -> Result<()> {
        bounded_id(id)?;
        bounded_id(digest)?;
        ensure!(
            description.len() <= 8192 && !description.trim().is_empty(),
            "missing approval description"
        );
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            let approval = Approval {
                approval_id: id.into(),
                action_digest: digest.into(),
                description: description.into(),
                expires_at_ms,
                phase: ApprovalPhase::Pending,
            };
            if let Some(old) = a.approvals.iter().find(|g| g.approval_id == id) {
                ensure!(
                    old.action_digest == digest
                        && old.description == description
                        && old.expires_at_ms == expires_at_ms,
                    "approval parameters changed"
                );
                return Ok(());
            }
            ensure!(
                a.phase == AttemptPhase::Running && now() < expires_at_ms,
                "approval admission closed"
            );
            ensure!(a.approvals.len() < 256, "attempt approval limit reached");
            a.approvals.push(approval.clone());
            tx.save_attempt()?;
            tx.event(
                Some(key),
                "approval_requested",
                None,
                serde_json::to_value(approval)?,
            )?;
            Ok(())
        })
    }

    pub(crate) fn invalidate_approval(
        &self,
        key: &AttemptKey,
        id: &str,
        digest: &str,
        reason: &str,
    ) -> Result<()> {
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            let approval = a
                .approvals
                .iter_mut()
                .find(|v| v.approval_id == id)
                .context("unknown approval")?;
            ensure!(approval.action_digest == digest, "approval digest conflict");
            if !matches!(
                approval.phase,
                ApprovalPhase::Pending | ApprovalPhase::Approved
            ) {
                return Ok(());
            }
            approval.phase = ApprovalPhase::Invalidated;
            tx.save_attempt()?;
            tx.event(
                Some(key),
                "approval_invalidated",
                None,
                json!({"approval_id":id,"reason":reason}),
            )?;
            Ok(())
        })
    }

    /// An approval decision alone never grants permission to send a response.
    /// Claim its release once, recording possible effects before entering I/O.
    pub fn release_approval(&self, key: &AttemptKey, id: &str, digest: &str) -> Result<()> {
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            let approval = a
                .approvals
                .iter_mut()
                .find(|g| g.approval_id == id)
                .context("unknown approval")?;
            ensure!(
                approval.phase == ApprovalPhase::Approved
                    && approval.action_digest == digest
                    && now() < approval.expires_at_ms,
                "approval expired or unavailable"
            );
            approval.phase = ApprovalPhase::Released;
            Self::start_action(tx, key, id, digest)
        })
    }

    pub fn control(&self, key: &AttemptKey, command: &ControlCommand) -> Result<ControlReceipt> {
        self.control_preflight(key, command, None)
    }

    pub(crate) fn control_preflight(
        &self,
        key: &AttemptKey,
        command: &ControlCommand,
        handoff: Option<(u64, Option<String>)>,
    ) -> Result<ControlReceipt> {
        bounded_id(&command.command_id)?;
        let sum = digest(&(key, command))?;
        let name = format!("cmd/{}/{}", hash(&key.run_id), hash(&command.command_id));
        self.transaction(&key.run_id, None, |tx| {
            if let Some((record, _)) = get::<RecordedCommand>(&self.state, &name)? {
                ensure!(record.digest == sum, "idempotency_conflict");
                return Ok(record.receipt);
            }
            let current = tx.run.current.as_ref().context("attempt missing")?;
            let status = if current.key != *key {
                ControlStatus::StaleFence
            } else if current.control_revision != command.control_revision {
                ControlStatus::ScopeChanged
            } else if matches!(command.action, ControlAction::Handoff { .. }) {
                match &handoff {
                    Some((cursor, _)) if *cursor != tx.run.last_cursor => {
                        ControlStatus::ScopeChanged
                    }
                    Some((_, Some(revision))) => {
                        self.apply_control(tx, key, &command.action, Some(revision))?
                    }
                    _ => ControlStatus::Blocked,
                }
            } else {
                self.apply_control(tx, key, &command.action, None)?
            };
            if status == ControlStatus::Accepted {
                let a = tx.current_mut(key)?;
                a.control_revision = a
                    .control_revision
                    .checked_add(1)
                    .context("control revision exhausted")?;
                tx.save_attempt()?;
            }
            let a = tx.run.current.as_ref().context("attempt missing")?;
            let receipt = ControlReceipt {
                command_id: command.command_id.clone(),
                key: key.clone(),
                status,
                control_revision: a.control_revision,
                phase: a.phase,
            };
            tx.writes.push(put(
                name.clone(),
                &RecordedCommand {
                    digest: sum.clone(),
                    receipt: receipt.clone(),
                },
                0,
            )?);
            tx.event(
                Some(key),
                "control_receipt",
                None,
                json!({"action":command.action,"receipt":receipt}),
            )?;
            Ok(receipt)
        })
    }

    fn apply_control(
        &self,
        tx: &mut Transaction<'_>,
        key: &AttemptKey,
        action: &ControlAction,
        target_revision: Option<&str>,
    ) -> Result<ControlStatus> {
        let a = tx.current_mut(key)?;
        match action {
            ControlAction::Cancel => {
                if a.phase.is_terminal() && a.handoff.take().is_some() {
                    super::leases::release(tx, key)?;
                    return Ok(ControlStatus::Accepted);
                }
                if (a.phase.is_terminal() || a.phase == AttemptPhase::Stopping)
                    && a.handoff.is_none()
                {
                    return Ok(ControlStatus::AlreadyResolved);
                }
                a.handoff = None;
                if a.phase != AttemptPhase::NeedsReconciliation {
                    a.phase = AttemptPhase::Stopping;
                }
                a.stop_requested = true;
                invalidate_approvals(a);
            }
            ControlAction::Handoff { profile_id, reason } => {
                bounded_id(profile_id)?;
                ensure!(
                    !reason.trim().is_empty() && reason.len() <= 4096,
                    "handoff reason missing or too long"
                );
                if !matches!(a.phase, AttemptPhase::Dispatching | AttemptPhase::Running)
                    || !a.pending_actions.is_empty()
                {
                    return Ok(ControlStatus::Blocked);
                }
                a.handoff = Some(Handoff {
                    profile_revision: target_revision.map(str::to_owned),
                    profile_id: profile_id.clone(),
                    reason: reason.clone(),
                });
                if !a.phase.is_terminal() {
                    a.phase = AttemptPhase::Stopping;
                    a.stop_requested = true;
                    invalidate_approvals(a);
                }
            }
            ControlAction::Approve {
                approval_id,
                action_digest,
            }
            | ControlAction::Deny {
                approval_id,
                action_digest,
            } => {
                if a.phase != AttemptPhase::Running {
                    return Ok(ControlStatus::Blocked);
                }
                let Some(g) = a
                    .approvals
                    .iter_mut()
                    .find(|g| g.approval_id == *approval_id)
                else {
                    return Ok(ControlStatus::ScopeChanged);
                };
                if g.action_digest != *action_digest || now() >= g.expires_at_ms {
                    return Ok(ControlStatus::ScopeChanged);
                }
                if g.phase != ApprovalPhase::Pending {
                    return Ok(ControlStatus::AlreadyResolved);
                }
                g.phase = if matches!(action, ControlAction::Approve { .. }) {
                    ApprovalPhase::Approved
                } else {
                    ApprovalPhase::Denied
                };
            }
            ControlAction::Reconcile {
                outcome,
                evidence,
                actor,
            } => {
                bounded_id(actor)?;
                ensure!(
                    !evidence.trim().is_empty() && evidence.len() <= 8192,
                    "missing or oversized reconciliation evidence"
                );
                ensure!(
                    outcome.is_terminal(),
                    "reconciliation must attest a terminal outcome"
                );
                if a.phase != AttemptPhase::NeedsReconciliation {
                    return Ok(ControlStatus::Blocked);
                }
                // The human's signed-in daemon command attests to this exact
                // fenced attempt and its recorded outstanding actions. Retain
                // those IDs and the previous report next to the named evidence.
                if *outcome == AttemptPhase::Settled {
                    // A named observation may resolve uncertainty about an
                    // effect, but does not fabricate a successful answer or a
                    // Work delivery. Require an immutable, readable result.
                    let pin = a
                        .report
                        .as_ref()
                        .and_then(|r| r.get("artifact"))
                        .map(|v| serde_json::from_value::<ArtifactRef>(v.clone()))
                        .transpose()?
                        .or_else(|| a.artifacts.iter().find(|p| p.id == "answer").cloned());
                    let Some(pin) = pin else {
                        return Ok(ControlStatus::Blocked);
                    };
                    if pin.key != *key
                        || self.read_artifact(&pin)?.trim().is_empty()
                        || a.work.is_some()
                            && a.report
                                .as_ref()
                                .and_then(|r| r.get("work_proposal"))
                                .is_none_or(|v| {
                                    serde_json::from_value::<crate::work::ReportDraft>(v.clone())
                                        .is_err()
                                })
                    {
                        return Ok(ControlStatus::Blocked);
                    }
                    let report = a.report.get_or_insert_with(|| json!({}));
                    report["artifact"] = serde_json::to_value(pin)?;
                    report["projection"] = json!("external");
                }
                let action_ids = std::mem::take(&mut a.pending_actions);
                for id in &action_ids {
                    a.note_effect(id, "reconciled")?;
                }
                let prior_report = a.report.take();
                let mut report = prior_report
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                report["reconciliation"] =
                    json!({"actor":actor,"evidence":evidence,"resolved_actions":action_ids});
                for id in &action_ids {
                    let name = super::effects::action_key(key, id);
                    let (mut entry, revision) =
                        get::<Value>(&self.state, &name)?.context("pending action disappeared")?;
                    entry["result"] = json!({"reconciliation_evidence":evidence,"actor":actor});
                    tx.writes.push(put(name, &entry, revision)?);
                }
                // The caller persists the incremented revision after the transition.
                Self::transition_finish(tx, key, *outcome, report)?;
            }
        }
        Ok(ControlStatus::Accepted)
    }
}

fn invalidate_approvals(a: &mut AttemptRecord) {
    for approval in &mut a.approvals {
        if matches!(
            approval.phase,
            ApprovalPhase::Pending | ApprovalPhase::Approved
        ) {
            approval.phase = ApprovalPhase::Invalidated;
        }
    }
}
