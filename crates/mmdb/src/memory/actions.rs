use crate::context::storage::*;
use crate::context::*;
use crate::memory::ScopedMemory;
use crate::{Actor, OperationId, Scope, TemporalFacts};

impl ScopedMemory<'_> {
    pub fn define_action(
        &self,
        operation: OperationId,
        definition: ActionDefinition,
    ) -> ContextResult<WriteReceipt> {
        self.write_action(operation, None, definition)
    }

    pub fn revise_action(
        &self,
        operation: OperationId,
        expected: RecordPin,
        definition: ActionDefinition,
    ) -> ContextResult<WriteReceipt> {
        self.write_action(operation, Some(expected), definition)
    }

    fn write_action(
        &self,
        operation: OperationId,
        expected: Option<RecordPin>,
        definition: ActionDefinition,
    ) -> ContextResult<WriteReceipt> {
        let _guard = self.records.db.write_lock.lock();
        let digest = self
            .records
            .digest("define-action", &(&expected, &definition))?;
        if let Some(receipt) = self.records.replay(operation, digest)? {
            return Ok(receipt);
        }
        self.records.check_scope(&definition.scope)?;
        validate_name(&definition.name, "action name")?;
        if definition.description.trim().is_empty()
            || definition.description.len() > 4096
            || definition.preconditions.len() > 32
        {
            return Err(ContextError::InvalidInput(
                "action description or condition bounds exceeded".into(),
            ));
        }
        self.validate_property_map(&definition.inputs)?;
        let target_type = self.type_definition_locked(&definition.target_type)?;
        if target_type.kind != TypeKind::Object
            || (target_type.scope != Scope::Personal && target_type.scope != definition.scope)
        {
            return Err(ContextError::InvalidInput(
                "action requires an accessible object type".into(),
            ));
        }
        for condition in &definition.preconditions {
            let property = match condition {
                ActionCondition::Equals { property, .. } | ActionCondition::Exists { property } => {
                    property
                }
            };
            let property_type = target_type.properties.get(property).ok_or_else(|| {
                ContextError::InvalidInput(
                    "action condition references an unknown target property".into(),
                )
            })?;
            if let ActionCondition::Equals { value, .. } = condition {
                self.validate_value(&property_type.value_type, value, &definition.scope)?;
            }
        }
        let information = match self.records.access.actor {
            Actor::Assistant => InformationKind::Inference,
            Actor::User | Actor::Operator => InformationKind::Instruction,
            _ => InformationKind::Observation,
        };
        self.records.validate_sources(
            &definition.scope,
            &definition.sources,
            information,
            expected.as_ref().map(|pin| &pin.record),
        )?;
        let key = name_key(
            TAG_ACTION_NAME,
            &self.records.access.owner,
            &definition.scope,
            &definition.name,
        )?;
        let pin = if let Some(expected) = expected {
            let previous = self.action_locked(&expected)?;
            if previous.name != definition.name || previous.scope != definition.scope {
                return Err(ContextError::InvalidInput(
                    "action identity and scope cannot change".into(),
                ));
            }
            self.records.next_revision(&expected)?.1
        } else if let Some(reference) = self.records.get_meta::<ContextRef>(&key)? {
            let previous = self.records.head_locked(&reference)?;
            if self.action_locked(&previous.pin)? != definition {
                return Err(ContextError::TypeConflict(definition.name));
            }
            return self.records.commit_operation(
                self.records.db.durable_batch(),
                operation,
                digest,
                WriteReceipt {
                    pin: previous.pin,
                    history_sequence: None,
                },
            );
        } else {
            self.records.fresh_pin(RecordKind::Action)
        };
        let bytes = encode(&definition)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(ContextError::BudgetExceeded);
        }
        let header = self.records.build_header(
            pin.clone(),
            definition.scope,
            None,
            definition.sources,
            information,
            TemporalFacts::observed_at(crate::now_ms()),
            bytes.len() as u64,
            self.records.content_digest(&bytes),
            None,
            None,
            None,
        );
        let mut batch = self.records.db.durable_batch();
        if pin.revision > 1 {
            self.records.advance_availability_epoch(&mut batch)?;
        }
        self.records.put_payload(&mut batch, &pin, &bytes);
        self.records.put_header(&mut batch, &header)?;
        batch.insert(&self.records.parts.meta, key, encode(&pin.record)?);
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

    pub fn find_action(
        &self,
        scope: &Scope,
        name: &str,
    ) -> ContextResult<Option<(RecordPin, ActionDefinition)>> {
        let _guard = self.records.db.write_lock.lock();
        self.records.check_scope(scope)?;
        validate_name(name, "action name")?;
        let Some(reference) = self.records.get_meta(&name_key(
            TAG_ACTION_NAME,
            &self.records.access.owner,
            scope,
            name,
        )?)?
        else {
            return Ok(None);
        };
        let header = self.records.head_locked(&reference)?;
        Ok(Some((header.pin.clone(), self.action_locked(&header.pin)?)))
    }

    /// Bounded discovery by object. Applicability does not grant execution rights.
    pub fn actions_for(
        &self,
        target: &RecordPin,
        limit: usize,
        after: Option<&ContextRef>,
    ) -> ContextResult<ActionPage> {
        let _guard = self.records.db.write_lock.lock();
        if target.record.kind != RecordKind::Object
            || self.records.head_locked(&target.record)?.pin != *target
        {
            return Err(ContextError::InvalidInput(
                "action target must be the current object version".into(),
            ));
        }
        if !self.records.available_locked(target, true)?
            || !self
                .records
                .header_locked(target)?
                .temporal
                .contains_valid_time(crate::now_ms())
        {
            return Err(ContextError::Unavailable(target.record.clone()));
        }
        let target_record = self.records.read_locked(target)?;
        let RecordBody::Object(properties) = target_record.body else {
            return Err(ContextError::InvalidInput(
                "action target must be an object".into(),
            ));
        };
        let (actions, next) =
            self.records
                .paginate_kind(RecordKind::Action, limit, after, "action", |header| {
                    if !self.records.available_locked(&header.pin, true)? {
                        return Ok(None);
                    }
                    let definition = self.action_locked(&header.pin)?;
                    if target_record.header.type_pin.as_ref() != Some(&definition.target_type)
                        || (definition.scope != Scope::Personal
                            && definition.scope != target_record.header.scope)
                    {
                        return Ok(None);
                    }
                    let preconditions_met = definition.preconditions.iter().all(|c| match c {
                        ActionCondition::Equals { property, value } => {
                            properties.get(property) == Some(value)
                        }
                        ActionCondition::Exists { property } => properties.contains_key(property),
                    });
                    Ok(Some(ActionOffer {
                        pin: header.pin,
                        definition,
                        preconditions_met,
                    }))
                })?;
        Ok(ActionPage { actions, next })
    }

    fn action_locked(&self, pin: &RecordPin) -> ContextResult<ActionDefinition> {
        if pin.record.kind != RecordKind::Action {
            return Err(ContextError::InvalidInput(
                "expected an action definition".into(),
            ));
        }
        if !self.records.available_locked(pin, false)? {
            return Err(ContextError::Unavailable(pin.record.clone()));
        }
        decode(
            &self
                .records
                .small_payload_locked(&self.records.header_locked(pin)?)?,
        )
    }
}
