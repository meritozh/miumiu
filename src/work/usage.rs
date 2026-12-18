//! Persistent work accounting. Reservations are conservative admission facts;
//! actual provider usage and unresolved requests remain distinguishable.
use super::{
    model::*,
    store::{WorkStore, NAMESPACE},
};
use crate::agent::types::TokenUsage;
use crate::runtime::execution::ModelCall;
use miumiu_core::WorkId;
use mmdb::{NamespacedStateMutation, StateMutation};
use serde::Serialize;

pub(crate) use super::model::{CallRecord, CallState};
pub use super::model::WorkUsage;

impl WorkStore {
    fn stored_usage(&self, id: WorkId) -> WorkResult<(WorkUsage, u64)> {
        Ok(self.get_rev(&usage_key(id))?.unwrap_or_default())
    }
    pub(crate) fn usage(&self, id: WorkId) -> WorkResult<WorkUsage> {
        Ok(self.stored_usage(id)?.0)
    }

    pub(crate) fn prepare_active_start(
        &self,
        id: WorkId,
        run: &str,
        budget: &WorkBudget,
    ) -> WorkResult<Vec<NamespacedStateMutation>> {
        let (mut usage, rev) = self.stored_usage(id)?;
        if usage.active_run.as_deref() == Some(run) || usage.finished_segments.contains_key(run) {
            return Err(WorkError::IdempotencyConflict);
        }
        check_block(usage.blocked(budget))?;
        usage.open_segments = add(usage.open_segments, 1)?;
        usage.active_run = Some(run.into());
        Ok(vec![put(usage_key(id), &usage, rev)?])
    }

    pub(crate) fn reserve_model(
        &self,
        id: WorkId,
        call: ModelCall,
        budget: &WorkBudget,
    ) -> WorkResult<()> {
        let (mut usage, rev) = self.stored_usage(id)?;
        if let Some(existing) = usage.calls.get(&call.id) {
            if existing.call != call {
                return Err(WorkError::IdempotencyConflict);
            }
            return Err(WorkError::Blocked(
                "model request already has a reservation",
            ));
        }
        let mut at_request = usage.clone();
        at_request.open_segments = 0;
        check_block(at_request.blocked(budget))?;
        let reserved = add(call.estimated_input_tokens, call.max_output_tokens)?;
        if budget.max_tokens.is_some_and(|max| {
            usage
                .total_tokens
                .saturating_add(usage.reserved_tokens)
                .saturating_add(reserved)
                > max
        }) {
            return Err(WorkError::BudgetExhausted);
        }
        usage.model_calls = add(usage.model_calls, 1)?;
        usage.reserved_tokens = add(usage.reserved_tokens, reserved)?;
        usage.unsettled_calls = add(usage.unsettled_calls, 1)?;
        usage.calls.insert(
            call.id.clone(),
            CallRecord {
                call,
                state: CallState::Reserved,
            },
        );
        self.state
            .apply_namespaced(vec![put(usage_key(id), &usage, rev)?])
            .map_err(WorkError::Storage)
    }

    /// Withdraws the reservation of a model call that was never sent: it costs nothing
    /// and does not count as a call. Only a still-reserved call can be released.
    pub(crate) fn release_model(&self, id: WorkId, call_id: &str, run_id: &str) -> WorkResult<()> {
        let (mut usage, rev) = self.stored_usage(id)?;
        let Some(existing) = usage.calls.get(call_id) else {
            return self.state.confirm_durable().map_err(WorkError::Storage);
        };
        if existing.call.run_id != run_id {
            return Err(WorkError::StaleExecution);
        }
        if existing.state != CallState::Reserved {
            return Err(WorkError::IdempotencyConflict);
        }
        let reserved = add(existing.call.estimated_input_tokens, existing.call.max_output_tokens)?;
        usage.reserved_tokens = usage
            .reserved_tokens
            .checked_sub(reserved)
            .ok_or_else(|| WorkError::Corrupt("negative token reservation".into()))?;
        usage.unsettled_calls = usage
            .unsettled_calls
            .checked_sub(1)
            .ok_or_else(|| WorkError::Corrupt("negative unsettled call count".into()))?;
        usage.model_calls = usage
            .model_calls
            .checked_sub(1)
            .ok_or_else(|| WorkError::Corrupt("negative model call count".into()))?;
        usage.calls.remove(call_id);
        self.state
            .apply_namespaced(vec![put(usage_key(id), &usage, rev)?])
            .map_err(WorkError::Storage)
    }

    /// Charges every model call whose usage stayed unknown after its round ended at the
    /// call's reserved upper bound (estimated input plus maximum output), so a Work
    /// blocked by uncertain usage can continue without ever under-counting its budget.
    /// Calls of `active_run`, the Work's current round, are still in flight and are left
    /// alone. (The usage record's own `active_run` may still name a round that a crash
    /// interrupted before it closed its segment.)
    pub(crate) fn bound_uncertain_calls(&self, id: WorkId, active_run: Option<&str>) -> WorkResult<u64> {
        let (mut usage, rev) = self.stored_usage(id)?;
        let mut bounded = 0;
        for record in usage.calls.values_mut() {
            if active_run == Some(record.call.run_id.as_str())
                || matches!(record.state, CallState::Known(_))
            {
                continue;
            }
            let input = record.call.estimated_input_tokens;
            let output = record.call.max_output_tokens;
            record.state = CallState::Known(TokenUsage {
                input_tokens: input,
                output_tokens: output,
                total_tokens: add(input, output)?,
                ..Default::default()
            });
            bounded += 1;
            usage.input_tokens = add(usage.input_tokens, input)?;
            usage.output_tokens = add(usage.output_tokens, output)?;
            usage.total_tokens = add(usage.total_tokens, add(input, output)?)?;
            usage.reserved_tokens = usage
                .reserved_tokens
                .checked_sub(add(input, output)?)
                .ok_or_else(|| WorkError::Corrupt("negative token reservation".into()))?;
            usage.unsettled_calls = usage
                .unsettled_calls
                .checked_sub(1)
                .ok_or_else(|| WorkError::Corrupt("negative unsettled call count".into()))?;
        }
        if bounded > 0 {
            self.state
                .apply_namespaced(vec![put(usage_key(id), &usage, rev)?])
                .map_err(WorkError::Storage)?;
        }
        Ok(bounded)
    }

    pub(crate) fn settle_model(
        &self,
        id: WorkId,
        call_id: &str,
        run_id: &str,
        actual: Option<TokenUsage>,
    ) -> WorkResult<()> {
        let (mut usage, rev) = self.stored_usage(id)?;
        let existing = usage.calls.get(call_id).ok_or(WorkError::NotFound)?;
        if existing.call.run_id != run_id {
            return Err(WorkError::StaleExecution);
        }
        match (&existing.state, &actual) {
            (CallState::Known(previous), Some(next)) if previous == next => {
                return self.state.confirm_durable().map_err(WorkError::Storage)
            }
            (CallState::Known(_), _) => return Err(WorkError::IdempotencyConflict),
            (CallState::Unknown, None) => {
                return self.state.confirm_durable().map_err(WorkError::Storage)
            }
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
            usage.input_tokens = add(usage.input_tokens, actual.input_tokens)?;
            usage.output_tokens = add(usage.output_tokens, actual.output_tokens)?;
            usage.total_tokens = add(usage.total_tokens, actual.total_tokens)?;
            usage.reserved_tokens = usage
                .reserved_tokens
                .checked_sub(call_reserved)
                .ok_or_else(|| WorkError::Corrupt("negative token reservation".into()))?;
            usage.unsettled_calls = usage
                .unsettled_calls
                .checked_sub(1)
                .ok_or_else(|| WorkError::Corrupt("negative unsettled call count".into()))?;
            CallState::Known(actual)
        } else {
            CallState::Unknown
        };
        usage.calls.get_mut(call_id).unwrap().state = new_state;
        self.state
            .apply_namespaced(vec![put(usage_key(id), &usage, rev)?])
            .map_err(WorkError::Storage)
    }

    pub(crate) fn finish_active(
        &self,
        id: WorkId,
        run_id: &str,
        elapsed_ms: u64,
    ) -> WorkResult<()> {
        let (mut usage, rev) = self.stored_usage(id)?;
        if let Some(&previous) = usage.finished_segments.get(run_id) {
            if previous != elapsed_ms {
                return Err(WorkError::IdempotencyConflict);
            }
            return self.state.confirm_durable().map_err(WorkError::Storage);
        }
        if usage.active_run.as_deref() != Some(run_id) {
            return Err(WorkError::NotFound);
        }
        usage.active_run = None;
        usage.finished_segments.insert(run_id.into(), elapsed_ms);
        usage.active_ms = add(usage.active_ms, elapsed_ms)?;
        usage.open_segments = usage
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
        self.state
            .apply_namespaced(vec![
                put(guard, &serde_json::Value::Null, revision)?,
                put(usage_key(id), &usage, rev)?,
            ])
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

pub(super) fn usage_operation(run: &str, call: &str) -> mmdb::OperationId {
    crate::runtime::context::operation_id(&format!("work-usage:{run}:{call}"))
}
pub(super) fn active_operation(run: &str) -> mmdb::OperationId {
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

pub(super) fn reserve_harness_usage(
    state: &mmdb::StateStore,
    id: WorkId,
) -> WorkResult<NamespacedStateMutation> {
    harness_usage(state, id, |u| {
        u.unknown_harness_call_counts = add(u.unknown_harness_call_counts, 1)?;
        u.unknown_harness_token_totals = add(u.unknown_harness_token_totals, 1)?;
        Ok(())
    })
}

pub(super) fn settle_harness_usage(
    state: &mmdb::StateStore,
    id: WorkId,
    report: &crate::harness::ledger::AttemptReport,
) -> WorkResult<NamespacedStateMutation> {
    let tokens = if report.not_started {
        Some(TokenUsage::default())
    } else {
        report.usage.clone()
    };
    let calls = if report.not_started { Some(0) } else { report.model_calls };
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