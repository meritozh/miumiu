use crate::context::storage::{encode, EvidenceView};
use crate::context::*;
use crate::memory::ScopedMemory;
use crate::{Actor, OperationId, Scope};
use std::collections::{BTreeMap, BTreeSet};

impl ScopedMemory<'_> {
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
        self.write_relation(operation, None, input)
    }

    pub fn revise_relation(
        &self,
        operation: OperationId,
        expected: RecordPin,
        input: RelationInput,
    ) -> ContextResult<WriteReceipt> {
        self.write_relation(operation, Some(expected), input)
    }

    fn write_relation(
        &self,
        operation: OperationId,
        expected: Option<RecordPin>,
        input: RelationInput,
    ) -> ContextResult<WriteReceipt> {
        let endpoints = Endpoints {
            from: input.from,
            to: input.to,
        };
        let object = ObjectInput {
            type_pin: input.type_pin,
            scope: input.scope,
            properties: input.properties,
            sources: input.sources,
            information: input.information,
            temporal: input.temporal,
        };
        self.write_data(operation, expected, object, Some(endpoints))
    }

    fn write_data(
        &self,
        operation: OperationId,
        expected: Option<RecordPin>,
        input: ObjectInput,
        endpoints: Option<Endpoints>,
    ) -> ContextResult<WriteReceipt> {
        let _guard = self.records.db.write_lock.lock();
        let digest = self
            .records
            .digest("save-context-record", &(&expected, &input, &endpoints))?;
        if let Some(receipt) = self.records.replay(operation, digest)? {
            return Ok(receipt);
        }
        let definition = self.type_definition_locked(&input.type_pin)?;
        let kind = if endpoints.is_some() {
            RecordKind::Relation
        } else {
            RecordKind::Object
        };
        let revising = expected.as_ref().map(|p| &p.record);
        if !input.temporal.has_valid_interval() {
            return Err(ContextError::InvalidInput(
                "valid time must use a non-empty [from, to) interval".into(),
            ));
        }
        self.records
            .validate_sources(&input.scope, &input.sources, input.information, revising)?;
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
        self.validate_properties(&definition, &input.properties, &input.scope)?;
        let (previous, pin) = if let Some(expected) = expected.as_ref() {
            if expected.record.kind != kind {
                return Err(ContextError::InvalidInput(
                    "record family cannot change".into(),
                ));
            }
            let (head, pin) = self.records.next_revision(expected)?;
            if head.information == InformationKind::Instruction
                && !matches!(self.records.access.actor, Actor::User | Actor::Operator)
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
            (None, self.records.fresh_pin(kind))
        };
        let bytes = encode(&input.properties)?;
        let header = self.records.build_header(
            pin.clone(),
            input.scope,
            Some(input.type_pin),
            input.sources,
            input.information,
            input.temporal,
            bytes.len() as u64,
            self.records.content_digest(&bytes),
            endpoints,
            None,
            None,
        );
        let mut batch = self.records.db.durable_batch();
        if previous.is_some() {
            self.records.advance_availability_epoch(&mut batch)?;
        }
        self.records.put_payload(&mut batch, &pin, &bytes);
        self.records.put_header(&mut batch, &header)?;
        self.records
            .replace_postings(&mut batch, &header, Some(&input.properties))?;
        self.records
            .replace_adjacency(&mut batch, previous.as_ref(), &header)?;
        self.records.commit_operation(
            batch,
            operation,
            digest,
            WriteReceipt {
                pin,
                history_sequence: None,
            },
        )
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
        if reference.kind == RecordKind::Memory {
            return Err(ContextError::InvalidInput(
                "a memory cannot be a relation endpoint".into(),
            ));
        }
        let header = self.records.head_locked(reference)?;
        if header.scope != *scope && header.scope != Scope::Personal {
            return Err(ContextError::AccessDenied);
        }
        if revising.is_none_or(|r| r != reference)
            && !self.records.available_walk(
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
}
