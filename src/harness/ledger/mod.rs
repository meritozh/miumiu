//! The dispatch commit is the last durable boundary before driver I/O. The
//! run head serializes all facts for that run, including control and replay.
//! A receipt found after a lost commit acknowledgement requires a durable read.
mod control;
mod effects;
mod leases;
pub use leases::LeaseConflict;
mod recovery;
mod types;
pub use types::*;

use anyhow::{bail, ensure, Context, Result};
use miumiu_core::RunContext;
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

const NS: &str = "runtime.harness_attempts_v1";
const VERSION: u32 = 1;
const MAX_FACT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct AttemptLedger {
    state: Arc<StateStore>,
    notify: Arc<tokio::sync::Notify>,
}

pub(crate) fn usage_tokens(usage: &Value) -> Option<u64> {
    let parts = usage["input_tokens"]
        .as_u64()?
        .checked_add(usage["output_tokens"].as_u64()?)?;
    Some(parts.max(usage["total_tokens"].as_u64()?))
}

fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn digest(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_FACT_BYTES,
        "harness fact exceeds size limit"
    );
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn bounded_id(id: &str) -> Result<()> {
    ensure!(
        !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control),
        "invalid harness identifier"
    );
    Ok(())
}

fn external_work_meter(scope: &Value, decision: &Value) -> bool {
    scope
        .get("external_driver")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            decision
                .get("selected")
                .and_then(Value::as_str)
                .is_some_and(|id| matches!(id, "codex" | "claude-code"))
        })
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn put(key: String, fact: &impl Serialize, revision: u64) -> Result<NamespacedStateMutation> {
    Ok(NamespacedStateMutation::new(
        NS,
        StateMutation::Put {
            key: key.into_bytes(),
            value: serde_json::to_value(fact)?,
            expected_revision: Some(revision),
        },
    ))
}

fn get<T: DeserializeOwned>(state: &StateStore, key: &str) -> Result<Option<(T, u64)>> {
    state
        .get(NS, key)?
        .map(|row| Ok((serde_json::from_value(row.value)?, row.revision)))
        .transpose()
}

fn head_key(run: &str) -> String {
    format!("run/{}", hash(run))
}

fn attempt_key(key: &AttemptKey) -> String {
    format!("attempt/{}", hash(&key.attempt_id))
}

fn event_prefix(run: &str) -> String {
    format!("event/{}/", hash(run))
}

struct Transaction<'a> {
    ledger: &'a AttemptLedger,
    run: RunSnapshot,
    revision: u64,
    writes: Vec<NamespacedStateMutation>,
}

impl Transaction<'_> {
    fn current(&self, key: &AttemptKey) -> Result<&AttemptRecord> {
        self.run
            .current
            .as_ref()
            .filter(|a| a.key == *key)
            .context("stale_fence")
    }

    fn current_mut(&mut self, key: &AttemptKey) -> Result<&mut AttemptRecord> {
        self.run
            .current
            .as_mut()
            .filter(|a| a.key == *key)
            .context("stale_fence")
    }

    fn event(
        &mut self,
        key: Option<&AttemptKey>,
        kind: &str,
        source: Option<&str>,
        payload: Value,
    ) -> Result<AttemptEvent> {
        let cursor = self
            .run
            .last_cursor
            .checked_add(1)
            .context("event cursor exhausted")?;
        let event = AttemptEvent {
            schema_version: VERSION,
            kind: kind.into(),
            key: key.cloned(),
            source_event_id: source.map(str::to_owned),
            cursor,
            at_ms: now(),
            run_id: self.run.run_id.clone(),
            session_id: self.run.session_id.clone(),
            payload,
        };
        self.writes.push(put(
            format!("{}{cursor:020}", event_prefix(&self.run.run_id)),
            &event,
            0,
        )?);
        self.run.last_cursor = cursor;
        Ok(event)
    }

    // Keep the immutable fence's last state separately after the run changes owners.
    fn save_attempt(&mut self) -> Result<()> {
        let a = self.run.current.as_mut().context("attempt missing")?;
        a.updated_at_ms = now();
        let key = attempt_key(&a.key);
        let revision = self.ledger.state.get(NS, &key)?.map_or(0, |r| r.revision);
        self.writes.push(put(key, a, revision)?);
        Ok(())
    }
}

impl AttemptLedger {
    pub fn new(state: Arc<StateStore>) -> Self {
        Self {
            state,
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub(crate) fn notified(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.notify.notified()
    }

    fn transaction<T>(
        &self,
        run_id: &str,
        seed: Option<&RunContext>,
        mut op: impl FnMut(&mut Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        bounded_id(run_id)?;
        let key = head_key(run_id);
        for _ in 0..32 {
            let (run, revision) = match get::<RunSnapshot>(&self.state, &key)? {
                Some((head, revision)) => {
                    ensure!(
                        head.schema_version == VERSION && head.run_id == run_id,
                        "unsupported harness run"
                    );
                    if let Some(seed) = seed {
                        ensure!(
                            head.session_id == seed.thread_id
                                && head.parent_run_id == seed.parent_run_id,
                            "run identity conflict"
                        );
                    }
                    (head, revision)
                }
                None => {
                    let seed = seed.context("harness run not found")?;
                    (
                        RunSnapshot {
                            schema_version: VERSION,
                            run_id: run_id.into(),
                            session_id: seed.thread_id.clone(),
                            parent_run_id: seed.parent_run_id.clone(),
                            current: None,
                            blocked: None,
                            last_cursor: 0,
                        },
                        0,
                    )
                }
            };
            let mut tx = Transaction {
                ledger: self,
                run,
                revision,
                writes: Vec::new(),
            };
            let value = op(&mut tx)?;
            if tx.writes.is_empty() {
                self.state.confirm_durable()?;
                return Ok(value);
            }
            tx.writes.push(put(key.clone(), &tx.run, tx.revision)?);
            match self.state.apply_namespaced(tx.writes) {
                Ok(()) => return Ok(value),
                Err(mmdb::core::Error::StateRevisionConflict { namespace, .. })
                    if namespace == "runtime.harness_inbox_v1" =>
                {
                    bail!("step input claim changed")
                }
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        bail!("harness state busy")
    }

    pub fn snapshot(&self, run_id: &str) -> Result<Option<RunSnapshot>> {
        let head = get::<RunSnapshot>(&self.state, &head_key(run_id))?.map(|(v, _)| v);
        ensure!(
            head.as_ref()
                .is_none_or(|h| h.schema_version == VERSION && h.run_id == run_id),
            "unsupported harness run"
        );
        Ok(head)
    }

    pub fn current(&self, run_id: &str) -> Result<Option<AttemptRecord>> {
        Ok(self.snapshot(run_id)?.and_then(|h| h.current))
    }

    pub fn attempt(&self, key: &AttemptKey) -> Result<Option<AttemptRecord>> {
        let record = get::<AttemptRecord>(&self.state, &attempt_key(key))?.map(|(v, _)| v);
        ensure!(
            record
                .as_ref()
                .is_none_or(|a| a.schema_version == VERSION && a.key == *key),
            "attempt identity conflict"
        );
        Ok(record)
    }

    pub fn blocked(&self, run: &RunContext, decision: Value) -> Result<()> {
        digest(&decision)?;
        self.transaction(&run.run_id, Some(run), |tx| {
            ensure!(
                tx.run
                    .current
                    .as_ref()
                    .is_none_or(|a| a.phase.is_terminal()),
                "attempt already active"
            );
            if tx.run.blocked.as_ref() != Some(&decision) {
                tx.run.blocked = Some(decision.clone());
                tx.event(None, "routing_blocked", None, decision.clone())?;
            }
            Ok(())
        })
    }

    pub fn dispatch(
        &self,
        run: &RunContext,
        expected: Option<&AttemptKey>,
        decision: Value,
        scope: Value,
    ) -> Result<AttemptRecord> {
        digest(&decision)?;
        digest(&scope)?;
        self.transaction(&run.run_id, Some(run), |tx| {
            if let Some(guard) = super::profiles::dispatch_guard(&self.state, &decision)? {
                tx.writes.push(guard);
            }
            let prior = tx.run.current.as_ref();
            ensure!(prior.map(|a| &a.key) == expected, "stale_fence");
            ensure!(
                prior.is_none_or(|a| a.phase.is_terminal()),
                "attempt is not at a verified handoff boundary"
            );
            if let Some(prior) = prior {
                ensure!(
                    prior
                        .handoff
                        .as_ref()
                        .is_some_and(|h| decision.get("selected").and_then(Value::as_str)
                            == Some(&h.profile_id)),
                    "previous attempt has no authorized handoff to target"
                );
                let outbox = format!("projection/{}", prior.key.attempt_id);
                if let Some(row) = self.state.get(NS, &outbox)? {
                    // Retire the previous output and issue its successor's
                    // dispatch fence in the same durable commit.
                    tx.writes.push(NamespacedStateMutation::new(
                        NS,
                        StateMutation::Delete {
                            key: outbox.into_bytes(),
                            expected_revision: Some(row.revision),
                        },
                    ));
                }
            }
            let fence = prior
                .map_or(0, |a| a.key.fence)
                .checked_add(1)
                .context("fence exhausted")?;
            if let Some(binding) = run.work {
                #[cfg(feature = "feature-work")]
                tx.writes.push(crate::work::harness_dispatch_guard(
                    &self.state,
                    binding,
                    &run.run_id,
                )?);
                #[cfg(not(feature = "feature-work"))]
                {
                    let _ = binding;
                    anyhow::bail!("work feature unavailable");
                }
            }
            #[cfg(feature = "feature-work")]
            if let Some(work) = run.work.filter(|_| external_work_meter(&scope, &decision)) {
                tx.writes.push(crate::work::reserve_harness_usage(
                    &self.state,
                    work.work_id,
                )?);
            }
            let key = AttemptKey {
                run_id: run.run_id.clone(),
                attempt_id: uuid::Uuid::new_v4().to_string(),
                fence,
            };
            let time = now();
            let attempt = AttemptRecord {
                schema_version: VERSION,
                key: key.clone(),
                session_id: run.thread_id.clone(),
                previous: expected.cloned(),
                work: run.work,
                work_report_applicable: None,
                phase: AttemptPhase::Dispatching,
                decision: decision.clone(),
                scope: scope.clone(),
                native: None,
                acknowledged: false,
                control_revision: 1,
                created_at_ms: time,
                updated_at_ms: time,
                report: None,
                artifacts: Vec::new(),
                pending_actions: Vec::new(),
                completed_effects: 0,
                recent_effects: vec![],
                approvals: Vec::new(),
                handoff: None,
                stop_requested: false,
                model_calls: 0,
                model_tokens: Some(0),
                open_model_requests: 0,
            };
            leases::acquire(tx, &key, &scope)?;
            tx.run.current = Some(attempt.clone());
            tx.run.blocked = None;
            tx.save_attempt()?;
            tx.event(
                Some(&key),
                "dispatch_intent",
                None,
                json!({"decision": decision}),
            )?;
            Ok(attempt)
        })
    }

    pub fn accepted(&self, key: &AttemptKey, native: Option<Value>) -> Result<AttemptRecord> {
        digest(&native)?;
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            ensure!(
                a.native.is_none() || native.is_none() || a.native == native,
                "native identity conflict"
            );
            let changed = !a.acknowledged || (a.native.is_none() && native.is_some());
            ensure!(
                matches!(
                    a.phase,
                    AttemptPhase::Dispatching | AttemptPhase::Running | AttemptPhase::Stopping
                ),
                "attempt no longer accepts acknowledgements"
            );
            if changed {
                a.acknowledged = true;
                if a.native.is_none() {
                    a.native = native.clone();
                }
                if a.phase == AttemptPhase::Dispatching {
                    a.phase = AttemptPhase::Running;
                }
                tx.save_attempt()?;
                tx.event(Some(key), "driver_accepted", None, Value::Null)?;
            }
            Ok(tx.current(key)?.clone())
        })
    }

    pub(crate) fn model_intent(
        &self,
        key: &AttemptKey,
        id: &str,
        binding: Value,
        claims: Vec<NamespacedStateMutation>,
    ) -> Result<()> {
        bounded_id(id)?;
        digest(&binding)?;
        ensure!(
            claims
                .iter()
                .all(|m| m.namespace() == "runtime.harness_inbox_v1"),
            "invalid model intent participant"
        );
        let name = format!("model/{}/{}", hash(&key.attempt_id), hash(id));
        self.transaction(&key.run_id, None, |tx| {
            ensure!(
                tx.current(key)?.phase == AttemptPhase::Running
                    && tx.current(key)?.pending_actions.is_empty(),
                "model admission closed"
            );
            ensure!(
                self.state.get(NS, &name)?.is_none(),
                "model request already dispatched"
            );
            if let Some(binding) = tx.current(key)?.work {
                #[cfg(feature = "feature-work")]
                tx.writes.push(crate::work::harness_dispatch_guard(
                    &self.state,
                    binding,
                    &key.run_id,
                )?);
                #[cfg(not(feature = "feature-work"))]
                {
                    let _ = binding;
                    anyhow::bail!("work feature unavailable");
                }
            }
            let a = tx.current_mut(key)?;
            a.model_calls = a.model_calls.saturating_add(1);
            a.open_model_requests = a.open_model_requests.saturating_add(1);
            tx.save_attempt()?;
            tx.writes.extend(claims.iter().cloned());
            let event = tx.event(Some(key), "model_request_intent", Some(id), binding.clone())?;
            tx.writes.push(put(name.clone(), &event.cursor, 0)?);
            Ok(())
        })
    }

    /// Record one bounded observation on an active attempt.
    pub fn record_event(
        &self,
        key: &AttemptKey,
        source_event_id: &str,
        kind: &str,
        payload: Value,
    ) -> Result<AttemptEvent> {
        bounded_id(source_event_id)?;
        bounded_id(kind)?;
        digest(&payload)?;
        self.transaction(&key.run_id, None, |tx| {
            ensure!(
                tx.current(key).is_ok_and(|a| !a.phase.is_terminal()),
                "attempt closed"
            );
            if kind == "model_response" {
                ensure!(
                    payload.get("request_id").and_then(Value::as_str).is_some(),
                    "response has no request"
                );
                let a = tx.current_mut(key)?;
                a.open_model_requests = a
                    .open_model_requests
                    .checked_sub(1)
                    .context("model response has no matching intent")?;
                a.model_tokens = a
                    .model_tokens
                    .zip(usage_tokens(&payload["actual_usage"]))
                    .and_then(|(cur, delta)| cur.checked_add(delta));
                tx.save_attempt()?;
            }
            tx.event(Some(key), kind, Some(source_event_id), payload.clone())
        })
    }

    pub fn events(&self, run_id: &str, after: u64, limit: usize) -> Result<Vec<AttemptEvent>> {
        let prefix = event_prefix(run_id);
        let cursor = format!("{prefix}{after:020}");
        self.state
            .scan_prefix_after(NS, &prefix, Some(cursor.as_bytes()), limit.min(256))?
            .into_iter()
            .map(|row| {
                let event: AttemptEvent = serde_json::from_value(row.value)?;
                ensure!(
                    event.schema_version == VERSION && event.run_id == run_id,
                    "unsupported attempt event"
                );
                Ok(event)
            })
            .collect()
    }
}
