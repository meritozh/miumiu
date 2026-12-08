use super::super::{Actor, OperationId, Scope, TemporalFacts};
use super::storage::*;
use super::*;

impl ContextStore<'_> {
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
        let _guard = self.db.write_lock.lock();
        let digest = self.digest("define-action", &(&expected, &definition))?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        self.check_scope(&definition.scope)?;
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
        let information = match self.access.actor {
            Actor::Assistant => InformationKind::Inference,
            Actor::User | Actor::Operator => InformationKind::Instruction,
            _ => InformationKind::Observation,
        };
        self.validate_sources(
            &definition.scope,
            &definition.sources,
            information,
            expected.as_ref().map(|pin| &pin.record),
        )?;
        let key = name_key(
            TAG_ACTION_NAME,
            &self.access.owner,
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
            self.next_revision(&expected)?.1
        } else if let Some(reference) = self.get_meta::<ContextRef>(&key)? {
            let previous = self.head_locked(&reference)?;
            if self.action_locked(&previous.pin)? != definition {
                return Err(ContextError::TypeConflict(definition.name));
            }
            return self.commit_operation(
                self.db.durable_batch(),
                operation,
                digest,
                WriteReceipt {
                    pin: previous.pin,
                    history_sequence: None,
                },
            );
        } else {
            self.fresh_pin(RecordKind::Action)
        };
        let bytes = encode(&definition)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(ContextError::BudgetExceeded);
        }
        let header = self.build_header(
            pin.clone(),
            definition.scope,
            None,
            definition.sources,
            information,
            TemporalFacts::observed_at(super::super::now_ms()),
            bytes.len() as u64,
            self.content_digest(&bytes),
            None,
            None,
            None,
        );
        let mut batch = self.db.durable_batch();
        if pin.revision > 1 {
            self.advance_availability_epoch(&mut batch)?;
        }
        self.put_payload(&mut batch, &pin, &bytes);
        self.put_header(&mut batch, &header)?;
        batch.insert(&self.parts.meta, key, encode(&pin.record)?);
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

    pub fn find_action(
        &self,
        scope: &Scope,
        name: &str,
    ) -> ContextResult<Option<(RecordPin, ActionDefinition)>> {
        let _guard = self.db.write_lock.lock();
        self.check_scope(scope)?;
        validate_name(name, "action name")?;
        let Some(reference) =
            self.get_meta(&name_key(TAG_ACTION_NAME, &self.access.owner, scope, name)?)?
        else {
            return Ok(None);
        };
        let header = self.head_locked(&reference)?;
        Ok(Some((header.pin.clone(), self.action_locked(&header.pin)?)))
    }

    /// Bounded discovery by object. Applicability does not grant execution rights.
    pub fn actions_for(
        &self,
        target: &RecordPin,
        limit: usize,
        after: Option<&ContextRef>,
    ) -> ContextResult<ActionPage> {
        let _guard = self.db.write_lock.lock();
        if target.record.kind != RecordKind::Object || self.head_locked(&target.record)?.pin != *target {
            return Err(ContextError::InvalidInput(
                "action target must be the current object version".into(),
            ));
        }
        if !self.available_locked(target, true)?
            || !self
                .header_locked(target)?
                .temporal
                .contains_valid_time(super::super::now_ms())
        {
            return Err(ContextError::Unavailable(target.record.clone()));
        }
        let target_record = self.read_locked(target)?;
        let RecordBody::Object(properties) = target_record.body else {
            return Err(ContextError::InvalidInput(
                "action target must be an object".into(),
            ));
        };
        let (actions, next) =
            self.paginate_kind(RecordKind::Action, limit, after, "action", |header| {
                if !self.available_locked(&header.pin, true)? {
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
        if !self.available_locked(pin, false)? {
            return Err(ContextError::Unavailable(pin.record.clone()));
        }
        decode(&self.small_payload_locked(&self.header_locked(pin)?)?)
    }
}
