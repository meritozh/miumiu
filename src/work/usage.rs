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
use std::collections::BTreeMap;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub finished_segments: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) calls: BTreeMap<String, CallRecord>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CallRecord {
    pub call: ModelCall,
    pub state: CallState,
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
        if usage.value.active_run.as_deref() == Some(run)
            || usage.value.finished_segments.contains_key(run)
        {
            return Err(WorkError::IdempotencyConflict);
        }
        check_block(usage.value.blocked(budget))?;
        usage.value.open_segments = add(usage.value.open_segments, 1)?;
        usage.value.active_run = Some(run.into());
        Ok(vec![put(usage_key(id), &usage.value, usage.revision)?])
    }

    pub(crate) fn reserve_model(
        &self,
        id: WorkId,
        call: ModelCall,
        budget: &WorkBudget,
    ) -> WorkResult<()> {
        let mut usage = self.stored_usage(id)?;
        if let Some(existing) = usage.value.calls.get(&call.id) {
            if existing.call != call {
                return Err(WorkError::IdempotencyConflict);
            }
            return Err(WorkError::Blocked(
                "model request already has a reservation",
            ));
        }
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
        usage.value.calls.insert(
            call.id.clone(),
            CallRecord {
                call,
                state: CallState::Reserved,
            },
        );
        self.commit_usage(vec![put(usage_key(id), &usage.value, usage.revision)?])
    }

    pub(crate) fn settle_model(
        &self,
        id: WorkId,
        call_id: &str,
        run_id: &str,
        actual: Option<TokenUsage>,
    ) -> WorkResult<()> {
        let mut usage = self.stored_usage(id)?;
        let existing = usage.value.calls.get(call_id).ok_or(WorkError::NotFound)?;
        if existing.call.run_id != run_id {
            return Err(WorkError::StaleExecution);
        }
        match (&existing.state, &actual) {
            (CallState::Known(previous), Some(next)) if previous == next => {
                return self.confirm_usage()
            }
            (CallState::Known(_), _) => return Err(WorkError::IdempotencyConflict),
            (CallState::Unknown, None) => return self.confirm_usage(),
            _ => {}
        }
        let call_reserved = add(
            existing.call.estimated_input_tokens,
            existing.call.max_output_tokens,
        )?;
        let new_state = if let Some(actual) = actual {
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
                .checked_sub(call_reserved)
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
        usage.value.calls.get_mut(call_id).unwrap().state = new_state;
        self.commit_usage(vec![put(usage_key(id), &usage.value, usage.revision)?])
    }

    pub(crate) fn finish_active(
        &self,
        id: WorkId,
        run_id: &str,
        elapsed_ms: u64,
    ) -> WorkResult<()> {
        let mut usage = self.stored_usage(id)?;
        if let Some(&previous) = usage.value.finished_segments.get(run_id) {
            if previous != elapsed_ms {
                return Err(WorkError::IdempotencyConflict);
            }
            return self.confirm_usage();
        }
        if usage.value.active_run.as_deref() != Some(run_id) {
            return Err(WorkError::NotFound);
        }
        usage.value.active_run = None;
        usage.value.finished_segments.insert(run_id.into(), elapsed_ms);
        usage.value.active_ms = add(usage.value.active_ms, elapsed_ms)?;
        usage.value.open_segments = usage
            .value
            .open_segments
            .checked_sub(1)
            .ok_or_else(|| WorkError::Corrupt("negative active segment count".into()))?;
        // Closing the active grant must also conflict with an in-flight
        // harness action admission that just observed this run as active.
        let guard = super::store::harness_guard_key(id);
        let revision = self
            .state
            .get(NAMESPACE, &guard)
            .map_err(WorkError::Storage)?
            .map_or(0, |r| r.revision);
        self.commit_usage(vec![
            put(guard, &serde_json::Value::Null, revision)?,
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
pub(super) fn usage_key(id: WorkId) -> String {
    format!("work/{id}/usage/current")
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