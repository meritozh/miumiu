use crate::{Actor, OperationId, RecordState};
use super::storage::table_key;
use super::*;
use std::collections::BTreeMap;

impl ContextStore<'_> {
    /// Validate a bounded planning/dispatch snapshot against current heads,
    /// lifecycle state, and transitive sources. Historical `read` stays exact.
    pub fn validate_current(
        &self,
        pins: &[RecordPin],
        valid_at_ms: Option<i64>,
    ) -> ContextResult<()> {
        self.validate_current_guard(pins, valid_at_ms, None)
            .map(|_| ())
    }

    /// Validate sources and retain their validity through a short synchronous
    /// commit in another store. See [`CurrentSourcesGuard`] for lock ordering.
    /// `expected_epoch` additionally protects observations made before this
    /// call, including a set of dependencies discovered by a prior query.
    pub fn validate_current_guard(
        &self,
        pins: &[RecordPin],
        valid_at_ms: Option<i64>,
        expected_epoch: Option<u64>,
    ) -> ContextResult<CurrentSourcesGuard<'_>> {
        if pins.len() > MAX_CONTEXT_SOURCES {
            return Err(ContextError::BudgetExceeded);
        }
        let guard = self.db.write_lock.lock();
        let availability_epoch = self.availability_epoch_locked()?;
        if let Some(expected) = expected_epoch {
            if expected != availability_epoch {
                return Err(ContextError::AvailabilityConflict {
                    expected,
                    actual: availability_epoch,
                });
            }
        }
        let mut memo = BTreeMap::new();
        for pin in pins {
            self.head_locked(&pin.record)?;
            if self
                .current_candidate(pin, valid_at_ms, &mut memo)?
                .is_none()
            {
                return Err(ContextError::Unavailable(pin.record.clone()));
            }
        }
        Ok(CurrentSourcesGuard {
            _lock: guard,
            availability_epoch,
        })
    }

    pub fn retract(
        &self,
        operation: OperationId,
        expected: RecordPin,
    ) -> ContextResult<WriteReceipt> {
        self.change_state(operation, expected, RecordState::Retracted)
    }

    /// Makes this record and payloads derived from it unavailable immediately.
    pub fn purge(
        &self,
        operation: OperationId,
        expected: RecordPin,
    ) -> ContextResult<WriteReceipt> {
        self.change_state(operation, expected, RecordState::Purged)
    }

    fn change_state(
        &self,
        operation: OperationId,
        expected: RecordPin,
        state: RecordState,
    ) -> ContextResult<WriteReceipt> {
        let _guard = self.db.write_lock.lock();
        if expected.record.kind == RecordKind::Type {
            return Err(ContextError::InvalidInput(
                "type versions cannot be retracted or purged".into(),
            ));
        }
        if expected.record.kind == RecordKind::Memory {
            return Err(ContextError::InvalidInput(
                "retire or purge a memory with retire_memory or purge_memory".into(),
            ));
        }
        let privileged = matches!(self.access.actor, Actor::User | Actor::Operator);
        if (state == RecordState::Purged || expected.record.kind == RecordKind::History)
            && !privileged
        {
            return Err(ContextError::AccessDenied);
        }
        let digest = self.digest("set-context-state", &(&expected, state))?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        let (previous, pin) = self.next_revision(&expected)?;
        if state == RecordState::Retracted
            && previous.information == InformationKind::Instruction
            && !privileged
        {
            return Err(ContextError::AccessDenied);
        }
        let mut header = previous.clone();
        header.pin = pin.clone();
        header.state = state;
        header.provenance = self.provenance();
        header.recorded_at_ms = crate::now_ms();
        let mut batch = self.db.durable_batch();
        let epoch = self.advance_availability_epoch(&mut batch)?;
        if state == RecordState::Purged || header.history.is_some() {
            self.invalidate_checkpoint_payloads(&mut batch, epoch)?;
        }
        if let Some(history) = &header.history {
            self.invalidate_message(&mut batch, history)?;
        }
        self.put_header(&mut batch, &header)?;
        self.replace_postings(&mut batch, &header, None)?;
        self.replace_adjacency(&mut batch, Some(&previous), &header)?;
        if state == RecordState::Purged {
            let prefix = table_key(&pin.record).into_bytes();
            for entry in self.db.records.payloads.prefix(prefix) {
                batch.remove(&self.db.records.payloads, entry?.0);
            }
        }
        self.commit_operation(
            batch,
            operation,
            digest,
            WriteReceipt {
                pin,
                history_sequence: header.history.as_ref().map(|history| history.sequence),
            },
        )
    }
}
