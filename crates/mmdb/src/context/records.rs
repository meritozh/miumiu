use super::super::{Actor, OperationId, RecordState, Scope};
use super::storage::*;
use super::*;
use std::collections::{BTreeMap, BTreeSet};

impl ContextStore<'_> {
    /// Validate a bounded planning/dispatch snapshot against current heads,
    /// lifecycle state, and transitive sources. Historical `read` stays exact.
    pub fn validate_current(
        &self,
        pins: &[RecordPin],
        valid_at_ms: Option<i64>,
    ) -> ContextResult<()> {
        let _guard = self.validate_current_guard(pins, valid_at_ms, None)?;
        Ok(())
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
        let mut memo = std::collections::BTreeMap::new();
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

    pub fn save_object(
        &self,
        operation: OperationId,
        input: ObjectInput,
    ) -> ContextResult<WriteReceipt> {
        self.write_data(operation, None, input, None)
    }

    pub fn revise_object(
        &self,
        operation: OperationId,
        expected: RecordPin,
        input: ObjectInput,
    ) -> ContextResult<WriteReceipt> {
        self.write_data(operation, Some(expected), input, None)
    }

    pub fn save_relation(
        &self,
        operation: OperationId,
        input: RelationInput,
    ) -> ContextResult<WriteReceipt> {
        self.relation_data(operation, None, input)
    }

    pub fn revise_relation(
        &self,
        operation: OperationId,
        expected: RecordPin,
        input: RelationInput,
    ) -> ContextResult<WriteReceipt> {
        self.relation_data(operation, Some(expected), input)
    }

    fn relation_data(
        &self,
        operation: OperationId,
        expected: Option<RecordPin>,
        input: RelationInput,
    ) -> ContextResult<WriteReceipt> {
        let (object, endpoints) = input.into_data();
        self.write_data(operation, expected, object, Some(endpoints))
    }

    fn write_data(
        &self,
        operation: OperationId,
        expected: Option<RecordPin>,
        input: ObjectInput,
        endpoints: Option<Endpoints>,
    ) -> ContextResult<WriteReceipt> {
        let _guard = self.db.write_lock.lock();
        let digest = self.digest("save-context-record", &(&expected, &input, &endpoints))?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        let definition = self.type_definition_locked(&input.type_pin)?;
        let mut batch = self.db.durable_batch();
        let pin = self.stage_data(
            &mut batch,
            expected.as_ref(),
            input,
            endpoints,
            &definition,
            expected.as_ref().map(|p| &p.record),
        )?;
        self.commit_operation(
            batch,
            operation,
            digest,
            WriteReceipt {
                pin,
                history_sequence: None,
            },
        )
    }

    /// Validate against the locked pre-commit view and stage all record projections.
    pub(crate) fn stage_data(
        &self,
        batch: &mut fjall::Batch,
        expected: Option<&RecordPin>,
        input: ObjectInput,
        endpoints: Option<Endpoints>,
        definition: &TypeDefinition,
        revising: Option<&ContextRef>,
    ) -> ContextResult<RecordPin> {
        let kind = if endpoints.is_some() {
            RecordKind::Relation
        } else {
            RecordKind::Object
        };
        input.temporal.validate()?;
        self.validate_sources(&input.scope, &input.sources, input.information, revising)?;
        if definition.scope != input.scope && definition.scope != Scope::Personal {
            return Err(ContextError::AccessDenied);
        }
        match (&definition.kind, &endpoints) {
            (TypeKind::Object, None) => {}
            (
                TypeKind::Relation {
                    from_types,
                    to_types,
                },
                Some(endpoints),
            ) => {
                self.validate_endpoint(&endpoints.from, from_types, &input.scope, revising)?;
                self.validate_endpoint(&endpoints.to, to_types, &input.scope, revising)?;
            }
            _ => {
                return Err(ContextError::InvalidInput(
                    "record and type categories disagree".into(),
                ))
            }
        }
        self.validate_properties(definition, &input.properties, &input.scope)?;
        let (previous, pin) = if let Some(expected) = expected {
            if expected.record.kind != kind {
                return Err(ContextError::InvalidInput(
                    "record family cannot change".into(),
                ));
            }
            let (head, pin) = self.next_revision(expected)?;
            if head.information == InformationKind::Instruction
                && !matches!(self.access.actor, Actor::User | Actor::Operator)
            {
                return Err(ContextError::AccessDenied);
            }
            if head.scope != input.scope
                || head.type_pin.as_ref().map(|pin| &pin.record) != Some(&input.type_pin.record)
            {
                return Err(ContextError::InvalidInput(
                    "record scope and type identity cannot change".into(),
                ));
            }
            (Some(head), pin)
        } else {
            (None, self.fresh_pin(kind))
        };
        let bytes = encode(&input.properties)?;
        let header = RecordHeader {
            pin: pin.clone(),
            scope: input.scope,
            state: RecordState::Active,
            type_pin: Some(input.type_pin),
            sources: input.sources,
            provenance: self.provenance(),
            information: input.information,
            temporal: input.temporal,
            recorded_at_ms: super::super::now_ms(),
            payload: PayloadDescriptor {
                revision: pin.revision,
                bytes: bytes.len() as u64,
                digest: self.content_digest(&bytes),
            },
            endpoints,
            history: None,
            checkpoint: None,
        };
        if previous.is_some() {
            self.advance_availability_epoch(batch)?;
        }
        self.put_payload(batch, &pin, &bytes);
        self.put_header(batch, &header)?;
        self.replace_postings(batch, &header, Some(&input.properties))?;
        self.replace_adjacency(batch, previous.as_ref(), &header)?;
        Ok(pin)
    }

    fn validate_endpoint(
        &self,
        reference: &ContextRef,
        types: &[ContextRef],
        scope: &Scope,
        revising: Option<&ContextRef>,
    ) -> ContextResult<()> {
        if reference.kind == RecordKind::Type {
            return Err(ContextError::InvalidInput(
                "a type definition cannot be a relation endpoint".into(),
            ));
        }
        let header = self.head_locked(reference)?;
        if header.scope != *scope && header.scope != Scope::Personal {
            return Err(ContextError::AccessDenied);
        }
        if revising.is_none_or(|r| r != reference)
            && !self.available_walk(
                &header.pin,
                EvidenceView::Current { revising },
                0,
                &mut 0,
                &mut BTreeSet::new(),
                &mut BTreeMap::new(),
            )?
        {
            return Err(ContextError::Unavailable(reference.clone()));
        }
        if !types.is_empty()
            && !header
                .type_pin
                .as_ref()
                .is_some_and(|pin| types.contains(&pin.record))
        {
            return Err(ContextError::InvalidInput(
                "relation endpoint has an incompatible type".into(),
            ));
        }
        Ok(())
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
        if (state == RecordState::Purged
            || matches!(
                expected.record.kind,
                RecordKind::History | RecordKind::ActionExecution
            ))
            && !matches!(self.access.actor, Actor::User | Actor::Operator)
        {
            return Err(ContextError::AccessDenied);
        }
        let digest = self.digest("set-context-state", &(&expected, state))?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        let (previous, pin) = self.next_revision(&expected)?;
        // `validate_sources` already forbids non-User/Operator actors from
        // *creating or revising* `Instruction` records. Retraction must be
        // symmetric: an Assistant must not be able to retract an Instruction
        // that it could not have authored. (Purple is already guarded above;
        // ordinary retractions of non-Instruction records stay allowed.)
        if state == RecordState::Retracted
            && previous.information == InformationKind::Instruction
            && !matches!(self.access.actor, Actor::User | Actor::Operator)
        {
            return Err(ContextError::AccessDenied);
        }
        let mut header = previous.clone();
        header.pin = pin.clone();
        header.state = state;
        header.provenance = self.provenance();
        header.recorded_at_ms = super::super::now_ms();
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
            for entry in self.parts.payloads.prefix(record_key(&pin.record)) {
                let (chunk_key, _) = entry?;
                batch.remove(&self.parts.payloads, chunk_key);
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

impl RelationInput {
    pub(crate) fn into_data(self) -> (ObjectInput, Endpoints) {
        let endpoints = Endpoints {
            from: self.from,
            to: self.to,
        };
        let object = ObjectInput {
            type_pin: self.type_pin,
            scope: self.scope,
            properties: self.properties,
            sources: self.sources,
            information: self.information,
            temporal: self.temporal,
        };
        (object, endpoints)
    }
}
