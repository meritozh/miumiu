use super::*;

#[derive(Serialize, Deserialize)]
struct Action {
    digest: String,
    result: Option<Value>,
}

pub(super) fn action_key(key: &AttemptKey, action_id: &str) -> String {
    format!("action/{}/{}", hash(&key.attempt_id), hash(action_id))
}

impl AttemptLedger {
    /// Success grants the caller the sole permission to enter this effect's
    /// I/O. An existing intent never grants permission again.
    pub fn action_started(&self, key: &AttemptKey, id: &str, digest: &str) -> Result<()> {
        bounded_id(id)?;
        bounded_id(digest)?;
        self.transaction(&key.run_id, None, |tx| {
            Self::start_action(tx, key, id, digest)
        })
    }

    pub(super) fn start_action(
        tx: &mut Transaction<'_>,
        key: &AttemptKey,
        id: &str,
        digest: &str,
    ) -> Result<()> {
        let name = action_key(key, id);
        ensure!(
            tx.ledger.state.get(NS, &name)?.is_none(),
            "action already dispatched"
        );
        if let Some(work) = tx.current(key)?.work {
            tx.writes.push(crate::work::harness_dispatch_guard(
                &tx.ledger.state,
                work,
                &key.run_id,
            )?);
        }
        let a = tx.current_mut(key)?;
        ensure!(a.phase == AttemptPhase::Running, "action admission closed");
        ensure!(
            a.pending_actions.len() < 256,
            "too many outstanding actions"
        );
        a.pending_actions.push(id.into());
        tx.writes.push(put(
            name,
            &Action {
                digest: digest.into(),
                result: None,
            },
            0,
        )?);
        tx.save_attempt()?;
        tx.event(
            Some(key),
            "action_intent",
            None,
            json!({"id":id,"digest":digest}),
        )?;
        Ok(())
    }

    pub fn action_finished(&self, key: &AttemptKey, id: &str, receipt: Value) -> Result<()> {
        ensure!(!receipt.is_null(), "missing action receipt");
        digest(&receipt)?;
        self.transaction(&key.run_id, None, |tx| {
            let name = action_key(key, id);
            let (mut action, rev) =
                get::<Action>(&self.state, &name)?.context("action was not dispatched")?;
            if let Some(result) = &action.result {
                ensure!(*result == receipt, "action receipt conflict");
                return Ok(());
            }
            let a = tx.current_mut(key)?;
            ensure!(
                a.pending_actions.iter().any(|p| p == id),
                "action is not pending"
            );
            a.pending_actions.retain(|p| p != id);
            a.note_effect(
                id,
                receipt
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("confirmed"),
            )?;
            action.result = Some(receipt.clone());
            tx.writes.push(put(name, &action, rev)?);
            tx.save_attempt()?;
            tx.event(
                Some(key),
                "action_receipt",
                None,
                json!({"id":id,"receipt":receipt}),
            )?;
            Ok(())
        })
    }

    pub fn artifact(&self, key: &AttemptKey, id: &str, content: &str) -> Result<ArtifactRef> {
        bounded_id(id)?;
        ensure!(
            content.len() <= MAX_FACT_BYTES,
            "artifact exceeds size limit"
        );
        let pin = ArtifactRef {
            key: key.clone(),
            id: id.into(),
            revision: 1,
            digest: hash(content),
            bytes: content.len(),
        };
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            if let Some(existing) = a.artifacts.iter().find(|f| f.id == id) {
                ensure!(existing == &pin, "artifact revision conflict");
                return Ok(existing.clone());
            }
            ensure!(
                !a.phase.is_terminal() && a.artifacts.len() < 64,
                "artifact admission closed"
            );
            let name = format!("blob/{}", pin.digest);
            if self.state.get(NS, &name)?.is_none() {
                tx.writes.push(put(name, &content, 0)?);
            }
            tx.current_mut(key)?.artifacts.push(pin.clone());
            tx.save_attempt()?;
            tx.event(
                Some(key),
                "artifact_committed",
                None,
                serde_json::to_value(&pin)?,
            )?;
            Ok(pin.clone())
        })
    }

    pub fn read_artifact(&self, pin: &ArtifactRef) -> Result<String> {
        let a = self
            .attempt(&pin.key)?
            .context("artifact attempt missing")?;
        ensure!(a.artifacts.contains(pin), "artifact revision unavailable");
        let (text, _) = get::<String>(&self.state, &format!("blob/{}", pin.digest))?
            .context("artifact content unavailable")?;
        ensure!(
            text.len() == pin.bytes && hash(&text) == pin.digest,
            "artifact content digest mismatch"
        );
        Ok(text)
    }

    pub fn finish(
        &self,
        key: &AttemptKey,
        phase: AttemptPhase,
        report: Value,
    ) -> Result<AttemptRecord> {
        ensure!(
            phase.is_terminal() || phase == AttemptPhase::NeedsReconciliation,
            "invalid finish phase"
        );
        let report_digest = digest(&report)?;
        let result = self.transaction(&key.run_id, None, |tx| {
            let prior = self.attempt(key)?.context("unknown attempt identity")?;
            if tx.current(key).is_ok()
                && (((prior.phase == phase
                    || (prior.phase == AttemptPhase::NeedsReconciliation
                        && !prior.pending_actions.is_empty()))
                    && prior.report.as_ref() == Some(&report))
                    || (phase == AttemptPhase::Settled
                        && prior.phase == AttemptPhase::Cancelled
                        && prior.report.as_ref().and_then(|r| r.get("observed_result"))
                            == Some(&report)))
            {
                return Ok(Some(prior));
            }
            if tx.current(key).is_err() || prior.phase.is_terminal() {
                let id = format!(
                    "late/{}/{}",
                    key.attempt_id,
                    digest(&(phase, &report_digest))?
                );
                if self.state.get(NS, &id)?.is_none() {
                    let event = tx.event(
                        Some(key),
                        "late_finish",
                        None,
                        json!({"phase":phase,"report":report}),
                    )?;
                    tx.writes.push(put(id, &event.cursor, 0)?);
                }
                return Ok(None);
            }
            let phase = if !prior.pending_actions.is_empty() {
                AttemptPhase::NeedsReconciliation
            } else {
                phase
            };
            if phase == AttemptPhase::Settled {
                ensure!(
                    prior.acknowledged
                        || prior.phase == AttemptPhase::Running
                        || prior.native.is_some(),
                    "missing driver acknowledgement"
                );
            }
            // Control and delivery serialize on the same head. A confirmed
            // completion after a committed cancel can settle the execution and
            // its usage, but cannot submit its answer on the user's behalf.
            let (phase, outcome) = if phase == AttemptPhase::Settled
                && prior.stop_requested
                && prior.handoff.is_none()
            {
                let error = "execution completed after cancellation";
                let mut cancelled = json!({"error":error, "usage":report.get("usage"),
                    "model_calls":report.get("model_calls"), "projection":report.get("projection"),
                    "terminal": crate::agent::types::AgentEvent::Error { message:error.into() }});
                cancelled["observed_result"] = report.clone();
                (AttemptPhase::Cancelled, cancelled)
            } else {
                (phase, report.clone())
            };
            Self::transition_finish(tx, key, phase, outcome)?;
            tx.save_attempt()?;
            Ok(Some(tx.current(key)?.clone()))
        })?;
        result.context("stale_fence")
    }

    pub(super) fn transition_finish(
        tx: &mut Transaction<'_>,
        key: &AttemptKey,
        phase: AttemptPhase,
        report: Value,
    ) -> Result<()> {
        let mut applicable = None;
        if phase.is_terminal() {
            if let Some(binding) = tx.current(key)?.work {
                let (guard, current) =
                    crate::work::harness_result_guard(&tx.ledger.state, binding, &key.run_id)?;
                tx.writes.push(guard);
                applicable = Some(current);
                if external_work_meter(&tx.current(key)?.scope, &tx.current(key)?.decision) {
                    tx.writes.push(crate::work::settle_harness_usage(
                        &tx.ledger.state,
                        binding.work_id,
                        &report,
                    )?);
                }
            }
        }
        let a = tx.current_mut(key)?;
        a.work_report_applicable = applicable;
        a.phase = phase;
        a.report = Some(report);
        for approval in &mut a.approvals {
            if matches!(
                approval.phase,
                ApprovalPhase::Pending | ApprovalPhase::Approved
            ) {
                approval.phase = ApprovalPhase::Invalidated;
            }
        }
        if phase.is_terminal() {
            if tx.current(key)?.handoff.is_none() {
                super::leases::release(tx, key)?;
            }
            if phase == AttemptPhase::Settled {
                let name = format!("last_success/{}", hash(&tx.run.session_id));
                let rev = tx.ledger.state.get(NS, &name)?.map_or(0, |r| r.revision);
                tx.writes.push(put(name, key, rev)?);
            }
        }
        let summary = json!({"phase":phase,"artifacts":tx.current(key)?.artifacts,"pending_actions":tx.current(key)?.pending_actions});
        let event = tx.event(Some(key), "attempt_outcome", None, summary)?;
        if phase.is_terminal() {
            tx.writes.push(put(
                format!("projection/{}", key.attempt_id),
                &(key, event.cursor),
                0,
            )?);
        }
        Ok(())
    }

    pub fn recent_success(&self, session_id: &str) -> Result<Option<AttemptRecord>> {
        match get::<AttemptKey>(&self.state, &format!("last_success/{}", hash(session_id)))? {
            Some((key, _)) => {
                let record = self.attempt(&key)?.context("successful attempt missing")?;
                ensure!(
                    record.session_id == session_id && record.phase == AttemptPhase::Settled,
                    "invalid success index"
                );
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }
}
