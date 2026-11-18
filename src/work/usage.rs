//! Persistent work accounting. Reservations are conservative admission facts;
//! actual provider usage and unresolved requests remain distinguishable.
use super::{
    contracts::*,
    model::Stored,
    store::{WorkStore, NAMESPACE},
};
use crate::agent::types::TokenUsage;
use crate::runtime::execution::ModelCall;
use miumiu_core::WorkId;
use mmdb::{NamespacedStateMutation, StateMutation};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkUsage {
    pub model_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub reserved_tokens: u64,
    pub unsettled_calls: u64,
    pub active_ms: u64,
    pub open_segments: u64,
    /// An external loop need not report how many provider calls it made.
    #[serde(default)]
    pub unknown_harness_call_counts: u64,
    #[serde(default)]
    pub unknown_harness_token_totals: u64,
}
impl WorkUsage {
    pub(crate) fn blocked(&self, budget: &WorkBudget) -> Option<RecoveryReason> {
        if (budget.max_tokens.is_some()
            && (self.unsettled_calls > 0 || self.unknown_harness_token_totals > 0))
            || (budget.max_model_calls.is_some() && self.unknown_harness_call_counts > 0)
            || (budget.max_active_ms.is_some() && self.open_segments > 0)
        {
            return Some(RecoveryReason::UsageUncertain);
        }
        if budget
            .max_model_calls
            .is_some_and(|max| self.model_calls >= max)
            || budget
                .max_tokens
                .is_some_and(|max| self.total_tokens >= max)
            || budget
                .max_active_ms
                .is_some_and(|max| self.active_ms >= max)
        {
            return Some(RecoveryReason::BudgetExhausted);
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CallState {
    Reserved,
    Unknown,
    Known(TokenUsage),
}
#[derive(Serialize, Deserialize)]
pub(crate) struct CallRecord {
    pub call: ModelCall,
    pub state: CallState,
    #[serde(default)]
    pub resolution_source: Option<mmdb::context::RecordPin>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct ActiveSegment {
    pub run_id: String,
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub resolution_source: Option<mmdb::context::RecordPin>,
}

impl WorkStore {
    fn stored_usage(&self, id: WorkId) -> WorkResult<Stored<WorkUsage>> {
        Ok(self.get(&usage_key(id))?.unwrap_or(Stored {
            value: WorkUsage::default(),
            revision: 0,
        }))
    }
    pub(crate) fn usage(&self, id: WorkId) -> WorkResult<WorkUsage> {
        Ok(self.stored_usage(id)?.value)
    }

    pub(crate) fn prepare_active_start(
        &self,
        id: WorkId,
        run: &str,
        budget: &WorkBudget,
    ) -> WorkResult<Vec<NamespacedStateMutation>> {
        let mut usage = self.stored_usage(id)?;
        check_block(usage.value.blocked(budget))?;
        usage.value.open_segments = add(usage.value.open_segments, 1)?;
        Ok(vec![
            put(usage_key(id), &usage.value, usage.revision)?,
            put(
                segment_key(id, run),
                &ActiveSegment {
                    run_id: run.into(),
                    elapsed_ms: None,
                    resolution_source: None,
                },
                0,
            )?,
        ])
    }

    pub(crate) fn reserve_model(
        &self,
        id: WorkId,
        call: ModelCall,
        budget: &WorkBudget,
    ) -> WorkResult<()> {
        let key = call_key(id, &call.id);
        if let Some(existing) = self.get::<CallRecord>(&key)? {
            if existing.value.call != call {
                return Err(WorkError::IdempotencyConflict);
            }
            return Err(WorkError::Blocked(
                "model request already has a reservation",
            ));
        }
        let mut usage = self.stored_usage(id)?;
        // This run's own open active segment is expected. It is checked by its
        // monotonic deadline; older unclosed segments were rejected at start.
        let mut at_request = usage.value.clone();
        at_request.open_segments = 0;
        check_block(at_request.blocked(budget))?;
        let reserved = add(call.estimated_input_tokens, call.max_output_tokens)?;
        if budget.max_tokens.is_some_and(|max| {
            usage
                .value
                .total_tokens
                .saturating_add(usage.value.reserved_tokens)
                .saturating_add(reserved)
                > max
        }) {
            return Err(WorkError::BudgetExhausted);
        }
        usage.value.model_calls = add(usage.value.model_calls, 1)?;
        usage.value.reserved_tokens = add(usage.value.reserved_tokens, reserved)?;
        usage.value.unsettled_calls = add(usage.value.unsettled_calls, 1)?;
        self.commit_usage(vec![
            put(
                key,
                &CallRecord {
                    call,
                    state: CallState::Reserved,
                    resolution_source: None,
                },
                0,
            )?,
            put(usage_key(id), &usage.value, usage.revision)?,
        ])
    }

    pub(crate) fn settle_model(
        &self,
        id: WorkId,
        call_id: &str,
        run_id: &str,
        actual: Option<TokenUsage>,
    ) -> WorkResult<()> {
        self.settle_model_evidence(id, call_id, run_id, actual, None)
    }
    pub(super) fn settle_model_evidence(
        &self,
        id: WorkId,
        call_id: &str,
        run_id: &str,
        actual: Option<TokenUsage>,
        evidence: Option<mmdb::context::RecordPin>,
    ) -> WorkResult<()> {
        let key = call_key(id, call_id);
        let mut record: Stored<CallRecord> = self.require(&key)?;
        if record.value.call.run_id != run_id {
            return Err(WorkError::StaleExecution);
        }
        match (&record.value.state, &actual) {
            (CallState::Known(previous), Some(next)) if previous == next => {
                return self.confirm_usage()
            }
            (CallState::Known(_), _) => return Err(WorkError::IdempotencyConflict),
            (CallState::Unknown, None) => return self.confirm_usage(),
            _ => {}
        }
        let mut usage = self.stored_usage(id)?;
        record.value.resolution_source = evidence;
        record.value.state = if let Some(actual) = actual {
            if actual.total_tokens < actual.input_tokens
                || actual.total_tokens < actual.output_tokens
            {
                return Err(WorkError::Invalid("invalid provider usage receipt"));
            }
            usage.value.input_tokens = add(usage.value.input_tokens, actual.input_tokens)?;
            usage.value.output_tokens = add(usage.value.output_tokens, actual.output_tokens)?;
            usage.value.total_tokens = add(usage.value.total_tokens, actual.total_tokens)?;
            usage.value.reserved_tokens = usage
                .value
                .reserved_tokens
                .checked_sub(add(
                    record.value.call.estimated_input_tokens,
                    record.value.call.max_output_tokens,
                )?)
                .ok_or_else(|| WorkError::Corrupt("negative token reservation".into()))?;
            usage.value.unsettled_calls = usage
                .value
                .unsettled_calls
                .checked_sub(1)
                .ok_or_else(|| WorkError::Corrupt("negative unsettled call count".into()))?;
            CallState::Known(actual)
        } else {
            CallState::Unknown
        };
        self.commit_usage(vec![
            put(key, &record.value, record.revision)?,
            put(usage_key(id), &usage.value, usage.revision)?,
        ])
    }

    pub(crate) fn finish_active(
        &self,
        id: WorkId,
        run_id: &str,
        elapsed_ms: u64,
    ) -> WorkResult<()> {
        self.finish_active_evidence(id, run_id, elapsed_ms, None)
    }
    pub(super) fn finish_active_evidence(
        &self,
        id: WorkId,
        run_id: &str,
        elapsed_ms: u64,
        evidence: Option<mmdb::context::RecordPin>,
    ) -> WorkResult<()> {
        let key = segment_key(id, run_id);
        let mut segment: Stored<ActiveSegment> = self.require(&key)?;
        if let Some(previous) = segment.value.elapsed_ms {
            if previous != elapsed_ms {
                return Err(WorkError::IdempotencyConflict);
            }
            return self.confirm_usage();
        }
        let mut usage = self.stored_usage(id)?;
        usage.value.active_ms = add(usage.value.active_ms, elapsed_ms)?;
        usage.value.open_segments = usage
            .value
            .open_segments
            .checked_sub(1)
            .ok_or_else(|| WorkError::Corrupt("negative active segment count".into()))?;
        segment.value.elapsed_ms = Some(elapsed_ms);
        segment.value.resolution_source = evidence;
        // Closing the active grant must also conflict with an in-flight
        // harness action admission that just observed this segment as open.
        let guard = super::store::harness_guard_key(id);
        let revision = self
            .state
            .get(NAMESPACE, &guard)
            .map_err(WorkError::Storage)?
            .map_or(0, |r| r.revision);
        self.commit_usage(vec![
            put(guard, &serde_json::Value::Null, revision)?,
            put(key, &segment.value, segment.revision)?,
            put(usage_key(id), &usage.value, usage.revision)?,
        ])
    }

    fn confirm_usage(&self) -> WorkResult<()> {
        self.state.confirm_durable().map_err(WorkError::Storage)
    }
    fn commit_usage(&self, mutations: Vec<NamespacedStateMutation>) -> WorkResult<()> {
        self.state
            .apply_namespaced(mutations)
            .map_err(WorkError::Storage)
    }
}
pub(super) fn check_block(reason: Option<RecoveryReason>) -> WorkResult<()> {
    match reason {
        Some(RecoveryReason::UsageUncertain) => Err(WorkError::UsageUncertain),
        Some(_) => Err(WorkError::BudgetExhausted),
        None => Ok(()),
    }
}
fn add(a: u64, b: u64) -> WorkResult<u64> {
    a.checked_add(b).ok_or(WorkError::LimitExceeded)
}
fn usage_key(id: WorkId) -> String {
    format!("work/{id}/usage/current")
}
fn call_key(id: WorkId, call: &str) -> String {
    format!(
        "work/{id}/usage/call/{}",
        blake3::hash(call.as_bytes()).to_hex()
    )
}
pub(super) fn segment_key(id: WorkId, run: &str) -> String {
    format!(
        "work/{id}/usage/active/{}",
        blake3::hash(run.as_bytes()).to_hex()
    )
}
fn put(key: String, value: &impl Serialize, revision: u64) -> WorkResult<NamespacedStateMutation> {
    Ok(NamespacedStateMutation::new(
        NAMESPACE,
        StateMutation::Put {
            key: key.into_bytes(),
            value: serde_json::to_value(value)?,
            expected_revision: Some(revision),
        },
    ))
}

/// Recovery provides a real persisted receipt. Neither retry nor elapsed wall
/// time is sufficient evidence to clear an uncertain resource record.
pub(crate) enum UsageResolution {
    Model { call_id: String, actual: TokenUsage },
    Active { elapsed_ms: u64 },
}
impl super::WorkEngine {
    pub(crate) fn usage_calls(
        &self,
        id: WorkId,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<CallRecord>> {
        self.store.work(id)?;
        self.store
            .page(&format!("work/{id}/usage/call/"), after, limit)
    }
    pub(crate) fn active_segments(
        &self,
        id: WorkId,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<ActiveSegment>> {
        self.store.work(id)?;
        self.store
            .page(&format!("work/{id}/usage/active/"), after, limit)
    }
    pub(crate) fn reconcile_usage(
        &self,
        id: WorkId,
        run_id: &str,
        resolution: UsageResolution,
        evidence: mmdb::context::RecordPin,
    ) -> WorkResult<()> {
        let gate = self.gate(id);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let _: Stored<super::model::ExecutionRound> =
            self.store.require(&super::store::round_key(id, run_id))?;
        let context = self
            .context
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let header = context
            .inspect_header(&evidence)
            .map_err(WorkError::SourceUnavailable)?;
        if header.provenance.run.as_deref() != Some(run_id) {
            return Err(WorkError::Invalid("usage evidence belongs to another run"));
        }
        let _source = context
            .validate_current_guard(std::slice::from_ref(&evidence), None, None)
            .map_err(WorkError::SourceUnavailable)?;
        let (operation, result) = match resolution {
            UsageResolution::Model { call_id, actual } => (
                usage_operation(run_id, &call_id),
                self.store.settle_model_evidence(
                    id,
                    &call_id,
                    run_id,
                    Some(actual),
                    Some(evidence),
                ),
            ),
            UsageResolution::Active { elapsed_ms } => (
                active_operation(run_id),
                self.store
                    .finish_active_evidence(id, run_id, elapsed_ms, Some(evidence)),
            ),
        };
        if result.is_ok() && control.uncertain == Some(operation) {
            control.uncertain = None;
        }
        result
    }
}

pub(super) fn usage_operation(run: &str, call: &str) -> mmdb::native_memory::OperationId {
    crate::runtime::context::operation_id(&format!("work-usage:{run}:{call}"))
}
pub(super) fn active_operation(run: &str) -> mmdb::native_memory::OperationId {
    crate::runtime::context::operation_id(&format!("work-active:{run}"))
}

/// The attempt head serializes exactly one reservation and one terminal cost
/// settlement. Known provider totals and unknown dimensions stay distinct.
fn harness_usage(
    state: &mmdb::StateStore,
    id: WorkId,
    change: impl FnOnce(&mut WorkUsage) -> WorkResult<()>,
) -> WorkResult<NamespacedStateMutation> {
    let key = usage_key(id);
    let entry = state.get(NAMESPACE, &key).map_err(WorkError::Storage)?;
    let revision = entry.as_ref().map_or(0, |r| r.revision);
    let mut usage = entry
        .map(|r| serde_json::from_value::<WorkUsage>(r.value))
        .transpose()?
        .unwrap_or_default();
    change(&mut usage)?;
    put(key, &usage, revision)
}

pub(crate) fn reserve_harness_usage(
    state: &mmdb::StateStore,
    id: WorkId,
) -> WorkResult<NamespacedStateMutation> {
    harness_usage(state, id, |u| {
        u.unknown_harness_call_counts = add(u.unknown_harness_call_counts, 1)?;
        u.unknown_harness_token_totals = add(u.unknown_harness_token_totals, 1)?;
        Ok(())
    })
}

pub(crate) fn settle_harness_usage(
    state: &mmdb::StateStore,
    id: WorkId,
    report: &serde_json::Value,
) -> WorkResult<NamespacedStateMutation> {
    let not_started = report
        .get("not_started")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let tokens = if not_started {
        Some(TokenUsage::default())
    } else {
        report
            .get("usage")
            .filter(|v| !v.is_null())
            .map(|v| serde_json::from_value::<TokenUsage>(v.clone()))
            .transpose()?
    };
    let calls = if not_started {
        Some(0)
    } else {
        report
            .get("model_calls")
            .and_then(serde_json::Value::as_u64)
    };
    harness_usage(state, id, |u| {
        if let Some(usage) = tokens {
            if usage.total_tokens < usage.input_tokens || usage.total_tokens < usage.output_tokens {
                return Err(WorkError::Invalid("invalid harness usage receipt"));
            }
            u.input_tokens = add(u.input_tokens, usage.input_tokens)?;
            u.output_tokens = add(u.output_tokens, usage.output_tokens)?;
            u.total_tokens = add(u.total_tokens, usage.total_tokens)?;
            u.unknown_harness_token_totals = u
                .unknown_harness_token_totals
                .checked_sub(1)
                .ok_or_else(|| WorkError::Corrupt("missing harness token reservation".into()))?;
        }
        if let Some(calls) = calls {
            u.model_calls = add(u.model_calls, calls)?;
            u.unknown_harness_call_counts = u
                .unknown_harness_call_counts
                .checked_sub(1)
                .ok_or_else(|| WorkError::Corrupt("missing harness call reservation".into()))?;
        }
        Ok(())
    })
}
